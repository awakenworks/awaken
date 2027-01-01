// @formal surface exclude=observability_adapter
// @formal owner crates/sdk/support/awaken-observability/src/profiling.rs
// @formal reason: Best-effort CPU sampling and pprof/Pyroscope export; profiling failures
// @formal reason: affect diagnostics only and never authorize or mutate product state.
//! Continuous CPU profiling (Pull `/debug/pprof/profile` + Push Pyroscope `/ingest`).
//!
//! Produces standard gzip-compressed `perftools.profiles.Profile` protobuf payloads
//! compatible with `go tool pprof`, Grafana Pyroscope, Parca, and Grafana Alloy
//! without requiring `protoc` at build time.

use std::collections::HashMap;
use std::fmt;
use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use awaken_sync::LeafLock;
use flate2::Compression;
use flate2::write::GzEncoder;
use prost::Message as _;

use crate::config::{ObservabilityConfig, ProfilingConfig};

/// Minimum allowed CPU profile capture window in seconds.
pub const MIN_PROFILE_SECONDS: u64 = 1;
/// Maximum allowed CPU profile capture window in seconds.
pub const MAX_PROFILE_SECONDS: u64 = 60;
/// Default CPU profile capture window in seconds when omitted by caller.
pub const DEFAULT_PROFILE_SECONDS: u64 = 10;
/// Minimum allowed sampling frequency in Hz.
pub const MIN_PROFILE_FREQUENCY_HZ: u32 = 10;
/// Maximum allowed sampling frequency in Hz.
pub const MAX_PROFILE_FREQUENCY_HZ: u32 = 1000;
/// Default sampling frequency in Hz (99 Hz avoids lockstep with 100 Hz OS ticks).
pub const DEFAULT_PROFILE_FREQUENCY_HZ: u32 = 99;
/// Canonical MIME type for gzipped `pprof.proto` responses.
pub const PPROF_CONTENT_TYPE: &str = "application/octet-stream";

/// Process-wide single-flight gate ensuring overlapping `/debug/pprof/profile`
/// scrapes or continuous push cycles never collide on the process `SIGPROF` timer.
static ACTIVE_CAPTURE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
/// Single-flight gate specifically for on-demand `/debug/pprof/profile` requests
/// so two simultaneous manual scrapes still fail fast with `AlreadyRunning` (409),
/// while a manual scrape cleanly preempts the next background continuous push window.
static ON_DEMAND_CAPTURE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();

fn capture_gate() -> &'static tokio::sync::Semaphore {
    ACTIVE_CAPTURE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

fn on_demand_gate() -> &'static tokio::sync::Semaphore {
    ON_DEMAND_CAPTURE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

struct ContinuousPusherHandle {
    stop: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
}

static CONTINUOUS_PUSHER: OnceLock<LeafLock<Option<ContinuousPusherHandle>>> = OnceLock::new();

fn continuous_pusher_slot() -> &'static LeafLock<Option<ContinuousPusherHandle>> {
    CONTINUOUS_PUSHER.get_or_init(|| LeafLock::new(None))
}

/// Errors returned by [`capture_cpu_profile_pprof_gz`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileCaptureError {
    /// Caller supplied an out-of-bounds `seconds` or `frequency` parameter.
    InvalidArgument(String),
    /// Another CPU profile capture is currently running in this process.
    AlreadyRunning,
    /// In-process signal-based CPU profiling is only supported on Unix targets.
    UnsupportedPlatform,
    /// Underlying profiler setup, symbol resolution, or encoding failed.
    Internal(String),
}

impl fmt::Display for ProfileCaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidArgument(msg) => write!(f, "invalid profile parameter: {msg}"),
            Self::AlreadyRunning => f.write_str("another CPU profile capture is already active"),
            Self::UnsupportedPlatform => {
                f.write_str("in-process CPU profiling is only supported on Unix platforms")
            }
            Self::Internal(msg) => write!(f, "CPU profile capture failed: {msg}"),
        }
    }
}

impl std::error::Error for ProfileCaptureError {}

/// Validate and normalize caller-supplied `(seconds, frequency_hz)` bounds.
pub fn validate_profile_params(
    seconds: u64,
    frequency_hz: u32,
) -> Result<(Duration, u32), ProfileCaptureError> {
    if !(MIN_PROFILE_SECONDS..=MAX_PROFILE_SECONDS).contains(&seconds) {
        return Err(ProfileCaptureError::InvalidArgument(format!(
            "seconds must be between {MIN_PROFILE_SECONDS} and {MAX_PROFILE_SECONDS}, got {seconds}"
        )));
    }
    if !(MIN_PROFILE_FREQUENCY_HZ..=MAX_PROFILE_FREQUENCY_HZ).contains(&frequency_hz) {
        return Err(ProfileCaptureError::InvalidArgument(format!(
            "frequency must be between {MIN_PROFILE_FREQUENCY_HZ} and {MAX_PROFILE_FREQUENCY_HZ} Hz, got {frequency_hz}"
        )));
    }
    Ok((Duration::from_secs(seconds), frequency_hz))
}

// ---------------------------------------------------------------------------
// Canonical `perftools.profiles.Profile` protobuf v3 wire definitions
// (https://github.com/google/pprof/blob/main/proto/profile.proto)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, prost::Message)]
struct PprofProfile {
    #[prost(message, repeated, tag = "1")]
    sample_type: Vec<PprofValueType>,
    #[prost(message, repeated, tag = "2")]
    sample: Vec<PprofSample>,
    #[prost(message, repeated, tag = "4")]
    location: Vec<PprofLocation>,
    #[prost(message, repeated, tag = "5")]
    function: Vec<PprofFunction>,
    #[prost(string, repeated, tag = "6")]
    string_table: Vec<String>,
    #[prost(int64, tag = "9")]
    time_nanos: i64,
    #[prost(int64, tag = "10")]
    duration_nanos: i64,
    #[prost(message, optional, tag = "11")]
    period_type: Option<PprofValueType>,
    #[prost(int64, tag = "12")]
    period: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PprofValueType {
    #[prost(int64, tag = "1")]
    r#type: i64,
    #[prost(int64, tag = "2")]
    unit: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PprofSample {
    #[prost(uint64, repeated, tag = "1")]
    location_id: Vec<u64>,
    #[prost(int64, repeated, tag = "2")]
    value: Vec<i64>,
    #[prost(message, repeated, tag = "3")]
    label: Vec<PprofLabel>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PprofLabel {
    #[prost(int64, tag = "1")]
    key: i64,
    #[prost(int64, tag = "2")]
    str: i64,
    #[prost(int64, tag = "3")]
    num: i64,
    #[prost(int64, tag = "4")]
    num_unit: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PprofLocation {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(uint64, tag = "3")]
    address: u64,
    #[prost(message, repeated, tag = "4")]
    line: Vec<PprofLine>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PprofLine {
    #[prost(uint64, tag = "1")]
    function_id: u64,
    #[prost(int64, tag = "2")]
    line: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PprofFunction {
    #[prost(uint64, tag = "1")]
    id: u64,
    #[prost(int64, tag = "2")]
    name: i64,
    #[prost(int64, tag = "3")]
    system_name: i64,
    #[prost(int64, tag = "4")]
    filename: i64,
}

struct StringTable {
    entries: Vec<String>,
    index: HashMap<String, i64>,
}

impl StringTable {
    fn new() -> Self {
        let mut index = HashMap::new();
        index.insert(String::new(), 0);
        Self {
            entries: vec![String::new()],
            index,
        }
    }

    fn intern(&mut self, value: &str) -> i64 {
        if let Some(&idx) = self.index.get(value) {
            return idx;
        }
        let idx = self.entries.len() as i64;
        self.entries.push(value.to_owned());
        self.index.insert(value.to_owned(), idx);
        idx
    }
}

/// Platform-neutral normalized sample frame used to build a `PprofProfile`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NormalizedFrame {
    name: String,
    system_name: String,
    filename: String,
    lineno: i64,
    address: u64,
}

#[derive(Debug, Clone)]
struct NormalizedSample {
    /// Leaf-first stack frames; each element may contain inlined symbols at one IP.
    frames: Vec<Vec<NormalizedFrame>>,
    thread_name: String,
    count: i64,
}

fn encode_samples_to_pprof_gz(
    samples: &[NormalizedSample],
    frequency_hz: u32,
    start_unix_nanos: i64,
    duration_nanos: i64,
) -> Result<Vec<u8>, ProfileCaptureError> {
    let mut strings = StringTable::new();
    let samples_str = strings.intern("samples");
    let count_str = strings.intern("count");
    let cpu_str = strings.intern("cpu");
    let nanoseconds_str = strings.intern("nanoseconds");
    let thread_key_str = strings.intern("thread");

    let period_nanos = 1_000_000_000_i64 / i64::from(frequency_hz.max(1));

    let mut functions: Vec<PprofFunction> = Vec::new();
    let mut function_ids: HashMap<(i64, i64, i64), u64> = HashMap::new();

    let mut locations: Vec<PprofLocation> = Vec::new();
    let mut location_ids: HashMap<(u64, Vec<(u64, i64)>), u64> = HashMap::new();

    let mut proto_samples: Vec<PprofSample> = Vec::with_capacity(samples.len());

    for sample in samples {
        if sample.count <= 0 {
            continue;
        }
        let mut loc_ids = Vec::with_capacity(sample.frames.len());
        for frame_symbols in &sample.frames {
            if frame_symbols.is_empty() {
                continue;
            }
            let address = frame_symbols[0].address;
            let mut lines = Vec::with_capacity(frame_symbols.len());
            let mut line_key = Vec::with_capacity(frame_symbols.len());
            for sym in frame_symbols {
                let name_idx = strings.intern(&sym.name);
                let sys_idx = strings.intern(&sym.system_name);
                let file_idx = strings.intern(&sym.filename);
                let fn_key = (name_idx, sys_idx, file_idx);
                let function_id = *function_ids.entry(fn_key).or_insert_with(|| {
                    let id = (functions.len() + 1) as u64;
                    functions.push(PprofFunction {
                        id,
                        name: name_idx,
                        system_name: sys_idx,
                        filename: file_idx,
                    });
                    id
                });
                lines.push(PprofLine {
                    function_id,
                    line: sym.lineno,
                });
                line_key.push((function_id, sym.lineno));
            }
            let loc_id = *location_ids.entry((address, line_key)).or_insert_with(|| {
                let id = (locations.len() + 1) as u64;
                locations.push(PprofLocation {
                    id,
                    address,
                    line: lines,
                });
                id
            });
            loc_ids.push(loc_id);
        }

        let mut labels = Vec::new();
        if !sample.thread_name.is_empty() {
            let thread_val = strings.intern(&sample.thread_name);
            labels.push(PprofLabel {
                key: thread_key_str,
                str: thread_val,
                num: 0,
                num_unit: 0,
            });
        }

        proto_samples.push(PprofSample {
            location_id: loc_ids,
            value: vec![sample.count, sample.count.saturating_mul(period_nanos)],
            label: labels,
        });
    }

    let profile = PprofProfile {
        sample_type: vec![
            PprofValueType {
                r#type: samples_str,
                unit: count_str,
            },
            PprofValueType {
                r#type: cpu_str,
                unit: nanoseconds_str,
            },
        ],
        sample: proto_samples,
        location: locations,
        function: functions,
        string_table: strings.entries,
        time_nanos: start_unix_nanos,
        duration_nanos,
        period_type: Some(PprofValueType {
            r#type: cpu_str,
            unit: nanoseconds_str,
        }),
        period: period_nanos,
    };

    let raw_bytes = profile.encode_to_vec();
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder
        .write_all(&raw_bytes)
        .map_err(|err| ProfileCaptureError::Internal(format!("gzip encode failed: {err}")))?;
    encoder
        .finish()
        .map_err(|err| ProfileCaptureError::Internal(format!("gzip finish failed: {err}")))
}

#[cfg(all(unix, not(kani)))]
fn normalize_pprof_report(report: &pprof::Report) -> Vec<NormalizedSample> {
    report
        .data
        .iter()
        .filter(|(_, count)| **count > 0)
        .map(|(frames, count)| {
            let normalized_frames = frames
                .frames
                .iter()
                .map(|symbols| {
                    symbols
                        .iter()
                        .map(|sym| NormalizedFrame {
                            name: sym.name(),
                            system_name: sym.sys_name().into_owned(),
                            filename: sym.filename().into_owned(),
                            lineno: i64::from(sym.lineno()),
                            address: sym.addr.map_or(0, |ptr| ptr as usize as u64),
                        })
                        .collect()
                })
                .collect();
            NormalizedSample {
                frames: normalized_frames,
                thread_name: frames.thread_name_or_id(),
                count: *count as i64,
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureMode {
    /// On-demand scrape (`/debug/pprof/profile`): fails fast with `AlreadyRunning`
    /// if another on-demand scrape is active, and waits for any active background
    /// continuous-push window to finish instead of starving behind the push loop.
    OnDemand,
    /// Background continuous push: yields whenever an on-demand scrape is waiting
    /// or active, and never blocks.
    BackgroundPush,
}

/// Capture a CPU profile for `duration` at `frequency_hz` and return gzipped
/// `perftools.profiles.Profile` protobuf bytes suitable for `go tool pprof`,
/// Grafana Pyroscope, Parca, or `/debug/pprof/profile`.
pub async fn capture_cpu_profile_pprof_gz(
    duration: Duration,
    frequency_hz: u32,
) -> Result<Vec<u8>, ProfileCaptureError> {
    capture_cpu_profile_pprof_gz_with_clock(
        duration,
        frequency_hz,
        crate::telemetry_clock(),
        CaptureMode::OnDemand,
    )
    .await
}

async fn capture_cpu_profile_pprof_gz_with_clock(
    duration: Duration,
    frequency_hz: u32,
    clock: Arc<dyn awaken_time::WallClock>,
    mode: CaptureMode,
) -> Result<Vec<u8>, ProfileCaptureError> {
    let seconds = duration.as_secs();
    if duration.subsec_nanos() != 0 {
        return Err(ProfileCaptureError::InvalidArgument(
            "duration must be a whole number of seconds".to_owned(),
        ));
    }
    let (duration, frequency_hz) = validate_profile_params(seconds, frequency_hz)?;

    let _on_demand_permit = match mode {
        CaptureMode::OnDemand => Some(
            on_demand_gate()
                .try_acquire()
                .map_err(|_| ProfileCaptureError::AlreadyRunning)?,
        ),
        CaptureMode::BackgroundPush => {
            if on_demand_gate().available_permits() == 0 {
                return Err(ProfileCaptureError::AlreadyRunning);
            }
            None
        }
    };

    let _permit = match mode {
        CaptureMode::OnDemand => capture_gate()
            .acquire()
            .await
            .map_err(|_| ProfileCaptureError::Internal("profiler gate closed".to_owned()))?,
        CaptureMode::BackgroundPush => capture_gate()
            .try_acquire()
            .map_err(|_| ProfileCaptureError::AlreadyRunning)?,
    };

    #[cfg(not(all(unix, not(kani))))]
    {
        let _ = (duration, frequency_hz, clock);
        Err(ProfileCaptureError::UnsupportedPlatform)
    }

    #[cfg(all(unix, not(kani)))]
    {
        let start_nanos = clock.now().as_unix_nanos_u64() as i64;
        let guard = pprof::ProfilerGuardBuilder::default()
            .frequency(frequency_hz as i32)
            .blocklist(&["libc", "libgcc", "pthread", "vdso"])
            .build()
            .map_err(|err| ProfileCaptureError::Internal(err.to_string()))?;

        tokio::time::sleep(duration).await;

        let end_nanos = clock.now().as_unix_nanos_u64() as i64;
        let duration_nanos = end_nanos
            .saturating_sub(start_nanos)
            .max(duration.as_nanos() as i64);

        let report = tokio::task::spawn_blocking(move || guard.report().build())
            .await
            .map_err(|err| ProfileCaptureError::Internal(format!("profiler join failed: {err}")))?
            .map_err(|err| ProfileCaptureError::Internal(err.to_string()))?;

        let samples = normalize_pprof_report(&report);
        encode_samples_to_pprof_gz(&samples, frequency_hz, start_nanos, duration_nanos)
    }
}

/// Build the Pyroscope `/ingest` URL for a completed continuous CPU profile window.
pub(crate) fn build_pyroscope_ingest_url(
    base_url: &str,
    app_name: &str,
    tags: &[(String, String)],
    from_unix_secs: u64,
    until_unix_secs: u64,
    frequency_hz: u32,
) -> String {
    let trimmed_base = base_url.trim_end_matches('/');
    let mut labeled_name = sanitize_pyroscope_identifier(app_name);
    if labeled_name.is_empty() {
        labeled_name.push_str("awaken");
    }
    let clean_tags: Vec<String> = tags
        .iter()
        .filter_map(|(k, v)| {
            let k = sanitize_pyroscope_identifier(k);
            let v = sanitize_pyroscope_tag_value(v);
            if k.is_empty() || v.is_empty() {
                None
            } else {
                Some(format!("{k}={v}"))
            }
        })
        .collect();
    if !clean_tags.is_empty() {
        labeled_name.push('{');
        labeled_name.push_str(&clean_tags.join(","));
        labeled_name.push('}');
    }
    let encoded_name = percent_encode_query_component(&labeled_name);
    format!(
        "{trimmed_base}/ingest?name={encoded_name}&from={from_unix_secs}&until={until_unix_secs}&format=pprof&sampleRate={frequency_hz}&spyName=awaken-rs"
    )
}

fn sanitize_pyroscope_identifier(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .collect()
}

fn sanitize_pyroscope_tag_value(raw: &str) -> String {
    raw.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '/' | ':'))
        .collect()
}

fn percent_encode_query_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            other => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{other:02X}");
            }
        }
    }
    out
}

/// Start the optional background Pyroscope-compatible continuous CPU profiler
/// when `config.profiling.pyroscope_url` is configured and a Tokio runtime is
/// entered. Best-effort: never blocks startup or fails the process.
pub(crate) fn init_continuous_profiling(config: &ObservabilityConfig) {
    let profiling = &config.profiling;
    let Some(base_url) = profiling
        .pyroscope_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
    else {
        return;
    };

    #[cfg(not(all(unix, not(kani))))]
    {
        let _ = base_url;
        tracing::warn!(
            "continuous profiling push configured, but in-process CPU profiling is only supported on Unix"
        );
        return;
    }

    #[cfg(all(unix, not(kani)))]
    {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(
                "continuous profiling push configured outside a Tokio runtime; background pusher not started"
            );
            return;
        };

        let interval_secs = profiling
            .push_interval
            .as_secs()
            .clamp(MIN_PROFILE_SECONDS, MAX_PROFILE_SECONDS);
        let frequency_hz = profiling
            .frequency_hz
            .clamp(MIN_PROFILE_FREQUENCY_HZ, MAX_PROFILE_FREQUENCY_HZ);
        let app_name = profiling
            .application_name
            .as_deref()
            .or(config.otel.service_name.as_deref())
            .unwrap_or("awaken")
            .to_owned();
        let tags = profiling.tags.clone();
        let client = match awaken_outbound_http::ExternalHttpClient::for_target(
            &base_url,
            Duration::from_secs(10),
        ) {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, "continuous profiling HTTP client init failed");
                return;
            }
        };

        let stop = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        {
            let mut slot = continuous_pusher_slot().lock();
            if let Some(previous) = slot.replace(ContinuousPusherHandle {
                stop: stop.clone(),
                notify: notify.clone(),
            }) {
                previous.stop.store(true, Ordering::SeqCst);
                previous.notify.notify_waiters();
            }
        }

        let clock = crate::telemetry_clock();
        tracing::info!(
            endpoint = %base_url,
            app = %app_name,
            interval_secs,
            frequency_hz,
            "started continuous CPU profiling push loop"
        );

        handle.spawn(run_continuous_push_loop(
            client,
            base_url,
            app_name,
            tags,
            Duration::from_secs(interval_secs),
            frequency_hz,
            clock,
            stop,
            notify,
        ));
    }
}

#[cfg(all(unix, not(kani)))]
#[expect(
    clippy::too_many_arguments,
    reason = "internal task entrypoint taking explicit injected dependencies"
)]
async fn run_continuous_push_loop(
    client: awaken_outbound_http::ExternalHttpClient,
    base_url: String,
    app_name: String,
    tags: Vec<(String, String)>,
    interval: Duration,
    frequency_hz: u32,
    clock: Arc<dyn awaken_time::WallClock>,
    stop: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
) {
    let mut last_error: Option<String> = None;
    let mut suppressed_repeats: u64 = 0;

    while !stop.load(Ordering::SeqCst) {
        let from_secs = clock.now().as_unix_nanos_u64() / 1_000_000_000;
        let capture = tokio::select! {
            _ = notify.notified() => break,
            result = capture_cpu_profile_pprof_gz_with_clock(
                interval,
                frequency_hz,
                clock.clone(),
                CaptureMode::BackgroundPush,
            ) => result,
        };
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let until_secs = (clock.now().as_unix_nanos_u64() / 1_000_000_000).max(from_secs + 1);
        let payload = match capture {
            Ok(bytes) => bytes,
            Err(ProfileCaptureError::AlreadyRunning) => {
                // A manual `/debug/pprof/profile` scrape is active; yield cleanly.
                tokio::select! {
                    _ = notify.notified() => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            }
            Err(error) => {
                record_push_error(
                    &mut last_error,
                    &mut suppressed_repeats,
                    error.to_string(),
                    "continuous CPU profile capture failed",
                );
                tokio::select! {
                    _ = notify.notified() => break,
                    () = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            }
        };

        let ingest_url = build_pyroscope_ingest_url(
            &base_url,
            &app_name,
            &tags,
            from_secs,
            until_secs,
            frequency_hz,
        );
        match client
            .post_bytes(&ingest_url, PPROF_CONTENT_TYPE, &[], payload)
            .await
        {
            Ok(reply) if reply.is_success() => {
                if last_error.take().is_some() {
                    tracing::info!(
                        suppressed_repeats,
                        endpoint = %base_url,
                        "continuous CPU profiling push recovered"
                    );
                    suppressed_repeats = 0;
                }
            }
            Ok(reply) => {
                record_push_error(
                    &mut last_error,
                    &mut suppressed_repeats,
                    format!("HTTP {}", reply.status()),
                    "continuous CPU profile push rejected by endpoint",
                );
            }
            Err(error) => {
                record_push_error(
                    &mut last_error,
                    &mut suppressed_repeats,
                    error.to_string(),
                    "continuous CPU profile push failed",
                );
            }
        }
    }
}

#[cfg(all(unix, not(kani)))]
fn record_push_error(
    last_error: &mut Option<String>,
    suppressed_repeats: &mut u64,
    message: String,
    summary: &'static str,
) {
    if last_error.as_deref() == Some(message.as_str()) {
        *suppressed_repeats = suppressed_repeats.saturating_add(1);
        tracing::debug!(
            error = %message,
            repeat_count = *suppressed_repeats,
            "{summary} (unchanged error)"
        );
    } else {
        let previous_suppressed = std::mem::take(suppressed_repeats);
        *last_error = Some(message.clone());
        tracing::warn!(
            error = %message,
            previous_suppressed,
            "{summary}"
        );
    }
}

/// Signal the background continuous profiling pusher (if active) to stop.
pub(crate) fn shutdown_profiling() {
    let handle = continuous_pusher_slot().lock().take();
    if let Some(handle) = handle {
        handle.stop.store(true, Ordering::SeqCst);
        handle.notify.notify_waiters();
    }
}

/// Resolve [`ProfilingConfig`] bounds cleanly for callers reading file/env settings.
pub fn normalize_profiling_config(mut config: ProfilingConfig) -> ProfilingConfig {
    let secs = config
        .push_interval
        .as_secs()
        .clamp(MIN_PROFILE_SECONDS, MAX_PROFILE_SECONDS);
    config.push_interval = Duration::from_secs(secs);
    config.frequency_hz = config
        .frequency_hz
        .clamp(MIN_PROFILE_FREQUENCY_HZ, MAX_PROFILE_FREQUENCY_HZ);
    config
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;
    use std::io::Read as _;

    #[test]
    fn pprof_protobuf_encoding_round_trips_with_canonical_fields() {
        let samples = vec![NormalizedSample {
            frames: vec![
                vec![NormalizedFrame {
                    name: "awaken_runtime::engine::infer_step".to_owned(),
                    system_name: "_ZN14awaken_runtime6engine10infer_stepE".to_owned(),
                    filename: "crates/sdk/runtime/awaken-runtime/src/engine/run_loop.rs".to_owned(),
                    lineno: 142,
                    address: 0x401234,
                }],
                vec![NormalizedFrame {
                    name: "tokio::runtime::task::raw::poll".to_owned(),
                    system_name: "_ZN5tokio7runtime4task3raw4pollE".to_owned(),
                    filename: "tokio/src/runtime/task/raw.rs".to_owned(),
                    lineno: 201,
                    address: 0x400100,
                }],
            ],
            thread_name: "tokio-runtime-worker".to_owned(),
            count: 7,
        }];

        let gz = encode_samples_to_pprof_gz(&samples, 99, 1_700_000_000_000_000_000, 1_000_000_000)
            .expect("encode pprof gz");
        assert!(gz.starts_with(&[0x1f, 0x8b]), "must be gzip compressed");

        let mut raw = Vec::new();
        GzDecoder::new(gz.as_slice())
            .read_to_end(&mut raw)
            .expect("gunzip");
        let decoded = PprofProfile::decode(raw.as_slice()).expect("decode pprof protobuf");

        assert_eq!(decoded.string_table[0], "", "string_table[0] must be empty");
        assert_eq!(decoded.sample_type.len(), 2);
        assert_eq!(
            decoded.string_table[decoded.sample_type[0].r#type as usize],
            "samples"
        );
        assert_eq!(
            decoded.string_table[decoded.sample_type[1].r#type as usize],
            "cpu"
        );
        assert_eq!(
            decoded.string_table[decoded.sample_type[1].unit as usize],
            "nanoseconds"
        );
        assert_eq!(decoded.sample.len(), 1);
        assert_eq!(decoded.sample[0].value[0], 7);
        assert_eq!(decoded.sample[0].value[1], 7 * (1_000_000_000 / 99));
        assert_eq!(decoded.location.len(), 2);
        assert_eq!(decoded.function.len(), 2);
        assert_eq!(decoded.sample[0].label.len(), 1);
        assert_eq!(
            decoded.string_table[decoded.sample[0].label[0].key as usize],
            "thread"
        );
        assert_eq!(
            decoded.string_table[decoded.sample[0].label[0].str as usize],
            "tokio-runtime-worker"
        );
    }

    #[test]
    fn pyroscope_ingest_url_encodes_app_tags_and_window() {
        let url = build_pyroscope_ingest_url(
            "http://127.0.0.1:4040/",
            "awaken-control",
            &[
                ("service".to_owned(), "control".to_owned()),
                ("env".to_owned(), "prod".to_owned()),
            ],
            1_700_000_000,
            1_700_000_015,
            99,
        );
        assert_eq!(
            url,
            "http://127.0.0.1:4040/ingest?name=awaken-control%7Bservice%3Dcontrol%2Cenv%3Dprod%7D&from=1700000000&until=1700000015&format=pprof&sampleRate=99&spyName=awaken-rs"
        );
    }

    #[test]
    fn validate_profile_params_enforces_bounds() {
        assert!(validate_profile_params(0, 99).is_err());
        assert!(validate_profile_params(61, 99).is_err());
        assert!(validate_profile_params(5, 9).is_err());
        assert!(validate_profile_params(5, 1001).is_err());
        assert_eq!(
            validate_profile_params(5, 99).unwrap(),
            (Duration::from_secs(5), 99)
        );
    }

    #[cfg(all(unix, not(kani)))]
    fn live_profiler_test_lock() -> &'static tokio::sync::Mutex<()> {
        static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
    }

    #[cfg(all(unix, not(kani)))]
    #[tokio::test]
    async fn live_capture_produces_valid_gzipped_pprof_and_blocks_concurrent_capture() {
        let _serial = live_profiler_test_lock().lock().await;
        let clock = awaken_time::system_clock();
        // Drive CPU work continuously for the entire sampling window until
        // capture completes so fast CPUs never finish burning before SIGPROF
        // arms.
        let keep_burning = Arc::new(AtomicBool::new(true));
        let burn = tokio::task::spawn_blocking({
            let keep_burning = keep_burning.clone();
            move || {
                let mut acc = 1_u64;
                // awaken-allow(wait): continuous CPU workload generator for SIGPROF sampling, not a readiness poll.
                while keep_burning.load(Ordering::Relaxed) {
                    acc = (1..200_000_u64).fold(acc, |acc, i| {
                        acc.wrapping_mul(6364136223846793005).wrapping_add(i)
                    });
                    std::hint::black_box(acc);
                }
                acc
            }
        });

        let capture_a = capture_cpu_profile_pprof_gz_with_clock(
            Duration::from_secs(1),
            99,
            clock.clone(),
            CaptureMode::OnDemand,
        );
        let capture_b = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            capture_cpu_profile_pprof_gz_with_clock(
                Duration::from_secs(1),
                99,
                clock.clone(),
                CaptureMode::OnDemand,
            )
            .await
        };

        let (res_a, res_b) = tokio::join!(capture_a, capture_b);
        keep_burning.store(false, Ordering::Relaxed);
        let _ = burn.await;

        assert_eq!(
            res_b,
            Err(ProfileCaptureError::AlreadyRunning),
            "concurrent CPU profile capture must be rejected with AlreadyRunning"
        );

        let gz = res_a.expect("primary CPU profile capture must succeed");
        assert!(gz.starts_with(&[0x1f, 0x8b]), "gzip magic header");
        let mut raw = Vec::new();
        GzDecoder::new(gz.as_slice())
            .read_to_end(&mut raw)
            .expect("gunzip");
        let decoded = PprofProfile::decode(raw.as_slice()).expect("decode pprof protobuf");
        assert_eq!(decoded.string_table[0], "");
        assert_eq!(decoded.sample_type.len(), 2);
        assert!(decoded.duration_nanos >= 1_000_000_000);
        assert!(
            !decoded.sample.is_empty(),
            "expected at least one CPU sample"
        );
    }

    #[cfg(all(unix, not(kani)))]
    #[tokio::test]
    async fn continuous_push_loop_delivers_valid_pprof_to_pyroscope_ingest() {
        let _serial = live_profiler_test_lock().lock().await;
        use axum::Router;
        use axum::extract::RawQuery;
        use axum::http::StatusCode;
        use axum::routing::post;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(String, Vec<u8>)>();
        let app = Router::new().route(
            "/ingest",
            post(move |RawQuery(query): RawQuery, body: axum::body::Bytes| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send((query.unwrap_or_default(), body.to_vec()));
                    StatusCode::OK
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let base_url = format!("http://{addr}");
        let client =
            awaken_outbound_http::ExternalHttpClient::for_target(&base_url, Duration::from_secs(5))
                .unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        let pusher = tokio::spawn(run_continuous_push_loop(
            client,
            base_url,
            "awaken-test".to_owned(),
            vec![("role".to_owned(), "control".to_owned())],
            Duration::from_secs(1),
            99,
            awaken_time::system_clock(),
            stop.clone(),
            notify.clone(),
        ));

        let (query, body) = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for continuous Pyroscope pprof delivery")
            .expect("continuous push channel closed before first delivery");
        stop.store(true, Ordering::SeqCst);
        notify.notify_waiters();
        let _ = tokio::time::timeout(Duration::from_secs(3), pusher).await;
        server.abort();

        assert!(query.contains("format=pprof"), "query={query}");
        assert!(query.contains("sampleRate=99"), "query={query}");
        assert!(query.contains("spyName=awaken-rs"), "query={query}");
        assert!(body.starts_with(&[0x1f, 0x8b]), "gzip pprof payload");
        let mut raw = Vec::new();
        GzDecoder::new(body.as_slice())
            .read_to_end(&mut raw)
            .expect("gunzip");
        let decoded = PprofProfile::decode(raw.as_slice()).expect("decode pprof");
        assert_eq!(decoded.sample_type.len(), 2);
    }
}
