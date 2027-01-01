// @formal surface exclude=secret_boundary
// @formal reason: GuardedWebFetcher owns outbound HTTP transport safety (resolve-and-pin SSRF,
// @formal reason: hop-by-hop redirects, and bounded streaming reads) and holds no Vault secrets.
// @formal owner crates/sdk/extensions/awaken-ext-builtin-tools/src/web.rs
//! Guarded outbound web fetch transport with delivery-time DNS resolve-and-pin
//! SSRF defense, hop-by-hop redirect validation, explicit deadlines, and
//! bounded streaming body reads.

use std::net::IpAddr;
use std::time::Duration;

use crate::{
    DEFAULT_CONNECT_TIMEOUT, TransportDeadline, install_rustls_crypto_provider, ip_is_global,
    resolve_global, rustls_client_builder, status_is_retryable,
};

/// Default raw response body ceiling (2 MiB) before extraction or truncation.
pub const DEFAULT_MAX_WEB_FETCH_BYTES: usize = 2 * 1024 * 1024;
/// Default hop ceiling for manual redirect following.
pub const DEFAULT_MAX_WEB_FETCH_REDIRECTS: usize = 5;
/// Default end-to-end request deadline for one web fetch hop.
pub const DEFAULT_WEB_FETCH_TIMEOUT: Duration = Duration::from_secs(30);
/// Default User-Agent identifying Awaken's web fetch client.
pub const DEFAULT_WEB_FETCH_USER_AGENT: &str = "Awaken-WebFetch/1.0";
/// Default Accept header preferring clean markdown/text when offered by origin.
pub const DEFAULT_WEB_FETCH_ACCEPT: &str =
    "text/markdown, text/plain;q=0.9, text/html;q=0.8, application/xhtml+xml;q=0.7, */*;q=0.1";

/// Resource and protocol bounds for [`GuardedWebFetcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFetchLimits {
    pub connect_timeout: Duration,
    pub total_timeout: Duration,
    pub max_body_bytes: usize,
    pub max_redirects: usize,
    pub user_agent: String,
    pub accept: String,
}

impl Default for WebFetchLimits {
    fn default() -> Self {
        Self {
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            total_timeout: DEFAULT_WEB_FETCH_TIMEOUT,
            max_body_bytes: DEFAULT_MAX_WEB_FETCH_BYTES,
            max_redirects: DEFAULT_MAX_WEB_FETCH_REDIRECTS,
            user_agent: DEFAULT_WEB_FETCH_USER_AGENT.to_owned(),
            accept: DEFAULT_WEB_FETCH_ACCEPT.to_owned(),
        }
    }
}

/// Completed HTTP response from [`GuardedWebFetcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFetchResponse {
    pub status: u16,
    pub final_url: String,
    pub content_type: Option<String>,
    pub body: Vec<u8>,
    pub body_truncated: bool,
    pub redirect_count: usize,
}

/// Typed transport failure from [`GuardedWebFetcher`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebFetchTransportError {
    InvalidUrl(String),
    SsrfBlocked(String),
    RedirectPolicyRejected(String),
    TooManyRedirects(usize),
    HttpStatus {
        status: u16,
        retryable: bool,
        message: String,
    },
    Transport {
        retryable: bool,
        message: String,
    },
}

impl WebFetchTransportError {
    /// Whether this transport error is transient and safe for idempotent GET fallback.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::HttpStatus { retryable, .. } | Self::Transport { retryable, .. } => *retryable,
            Self::InvalidUrl(_)
            | Self::SsrfBlocked(_)
            | Self::RedirectPolicyRejected(_)
            | Self::TooManyRedirects(_) => false,
        }
    }
}

impl std::fmt::Display for WebFetchTransportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid web fetch URL: {msg}"),
            Self::SsrfBlocked(msg) => write!(f, "url_not_allowed (SSRF guard): {msg}"),
            Self::RedirectPolicyRejected(msg) => {
                write!(f, "url_not_allowed (redirect rejected): {msg}")
            }
            Self::TooManyRedirects(limit) => {
                write!(f, "web_fetch exceeded maximum redirect hops ({limit})")
            }
            Self::HttpStatus {
                status, message, ..
            } => {
                write!(f, "web_fetch HTTP {status}: {message}")
            }
            Self::Transport { message, .. } => write!(f, "web_fetch transport error: {message}"),
        }
    }
}

impl std::error::Error for WebFetchTransportError {}

/// HTTP(S) GET fetcher with resolve-and-pin SSRF defense and per-hop redirect
/// policy enforcement.
#[derive(Debug, Clone)]
pub struct GuardedWebFetcher {
    limits: WebFetchLimits,
    ssrf_guard: bool,
    allowed_loopback_ips: Vec<IpAddr>,
}

impl GuardedWebFetcher {
    /// Production constructor: enforces DNS resolve-and-pin SSRF checks on the
    /// initial URL and every redirect hop, disables ambient proxies, and caps
    /// response size and deadlines.
    #[must_use]
    pub fn guarded(limits: WebFetchLimits) -> Self {
        install_rustls_crypto_provider();
        Self {
            limits,
            ssrf_guard: true,
            allowed_loopback_ips: Vec::new(),
        }
    }

    /// Explicitly admit specific loopback IP literals (e.g. `127.0.0.1` / `::1`)
    /// when operator policy names them directly. Non-loopback private/metadata
    /// IPs are ignored so cloud metadata and RFC1918 ranges remain fail-closed.
    #[must_use]
    pub fn with_allowed_loopback_ips(mut self, ips: impl IntoIterator<Item = IpAddr>) -> Self {
        self.allowed_loopback_ips = ips.into_iter().filter(IpAddr::is_loopback).collect();
        self
    }

    /// Test-only constructor that permits loopback/private targets so local
    /// mock servers can exercise redirect, streaming-cap, and extraction logic.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn unguarded_for_tests(limits: WebFetchLimits) -> Self {
        install_rustls_crypto_provider();
        Self {
            limits,
            ssrf_guard: false,
            allowed_loopback_ips: Vec::new(),
        }
    }

    #[must_use]
    pub fn limits(&self) -> &WebFetchLimits {
        &self.limits
    }

    /// Execute an HTTP(S) GET, validating every redirect hop via
    /// `allow_redirect_hop` and (when guarded) re-running SSRF DNS resolution
    /// and address pinning before opening each connection.
    pub async fn get<F>(
        &self,
        initial_url: &str,
        headers: &[(String, String)],
        allow_redirect_hop: F,
    ) -> Result<WebFetchResponse, WebFetchTransportError>
    where
        F: FnMut(&str) -> Result<(), String>,
    {
        // Share one end-to-end deadline across DNS resolution, all redirect
        // hops, and body streaming so a chain of slow redirects cannot multiply
        // `total_timeout` by `max_redirects + 1`.
        tokio::time::timeout(
            self.limits.total_timeout,
            self.get_within_budget(initial_url, headers, allow_redirect_hop),
        )
        .await
        .map_err(|_| WebFetchTransportError::Transport {
            retryable: true,
            message: format!(
                "web fetch exceeded total deadline ({:?}) across redirect hops",
                self.limits.total_timeout
            ),
        })?
    }

    async fn get_within_budget<F>(
        &self,
        initial_url: &str,
        headers: &[(String, String)],
        mut allow_redirect_hop: F,
    ) -> Result<WebFetchResponse, WebFetchTransportError>
    where
        F: FnMut(&str) -> Result<(), String>,
    {
        let mut current =
            parse_fetch_url(initial_url, self.ssrf_guard, &self.allowed_loopback_ips)?;
        let mut redirect_count = 0usize;

        loop {
            let client = self.client_for_hop(&current).await?;
            let has_accept_encoding = headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("accept-encoding"));
            let mut request = client
                .get(current.as_str())
                .header(reqwest::header::USER_AGENT, &self.limits.user_agent)
                .header(reqwest::header::ACCEPT, &self.limits.accept);
            if !has_accept_encoding {
                request = request.header(reqwest::header::ACCEPT_ENCODING, "gzip, deflate");
            }
            for (name, value) in headers {
                request = request.header(name.as_str(), value.as_str());
            }

            let mut response = request
                .send()
                .await
                .map_err(|error| classify_reqwest_error(&error))?;

            let status = response.status().as_u16();
            if is_redirect_status(status) {
                let location = response
                    .headers()
                    .get(reqwest::header::LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::trim)
                    .filter(|value| !value.is_empty());

                let Some(location) = location else {
                    return Err(WebFetchTransportError::HttpStatus {
                        status,
                        retryable: false,
                        message: "redirect response missing Location header".into(),
                    });
                };

                if redirect_count >= self.limits.max_redirects {
                    return Err(WebFetchTransportError::TooManyRedirects(
                        self.limits.max_redirects,
                    ));
                }

                let next = current.join(location).map_err(|error| {
                    WebFetchTransportError::InvalidUrl(format!(
                        "invalid redirect Location: {error}"
                    ))
                })?;
                let next =
                    parse_fetch_url(next.as_str(), self.ssrf_guard, &self.allowed_loopback_ips)?;

                if let Err(reason) = allow_redirect_hop(next.as_str()) {
                    return Err(WebFetchTransportError::RedirectPolicyRejected(reason));
                }

                current = next;
                redirect_count += 1;
                continue;
            }

            if !(200..300).contains(&status) {
                return Err(WebFetchTransportError::HttpStatus {
                    status,
                    retryable: status_is_retryable(status),
                    message: response
                        .status()
                        .canonical_reason()
                        .unwrap_or("unexpected status")
                        .to_owned(),
                });
            }

            let content_type = response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned);

            let encoding = parse_content_encoding(response.headers())?;
            let (body, body_truncated) =
                read_bounded_body(&mut response, encoding, self.limits.max_body_bytes).await?;

            return Ok(WebFetchResponse {
                status,
                final_url: current.into(),
                content_type,
                body,
                body_truncated,
                redirect_count,
            });
        }
    }

    async fn client_for_hop(
        &self,
        url: &reqwest::Url,
    ) -> Result<reqwest::Client, WebFetchTransportError> {
        let mut builder = rustls_client_builder(TransportDeadline::Total {
            connect: self.limits.connect_timeout,
            total: self.limits.total_timeout,
        })
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none());

        if self.ssrf_guard {
            let host = raw_host_without_brackets(url)?;
            let port = url.port_or_known_default().unwrap_or(80);
            if let Ok(ip) = host.trim_end_matches('.').parse::<IpAddr>()
                && ip.is_loopback()
                && self.allowed_loopback_ips.contains(&ip)
            {
                builder = builder.resolve_to_addrs(&host, &[std::net::SocketAddr::new(ip, port)]);
            } else {
                let addrs = resolve_global(&host, port)
                    .await
                    .map_err(WebFetchTransportError::SsrfBlocked)?;
                builder = builder.resolve_to_addrs(&host, &addrs);
            }
        }

        builder
            .build()
            .map_err(|error| WebFetchTransportError::Transport {
                retryable: false,
                message: error.to_string(),
            })
    }
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn classify_reqwest_error(error: &reqwest::Error) -> WebFetchTransportError {
    let retryable = error.is_timeout() || error.is_connect() || error.is_request();
    WebFetchTransportError::Transport {
        retryable,
        message: error.to_string(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyEncoding {
    Identity,
    Gzip,
    Deflate,
}

fn parse_content_encoding(
    headers: &reqwest::header::HeaderMap,
) -> Result<BodyEncoding, WebFetchTransportError> {
    let mut encodings = Vec::new();
    for value in headers.get_all(reqwest::header::CONTENT_ENCODING) {
        let raw = value
            .to_str()
            .map_err(|_| WebFetchTransportError::Transport {
                retryable: false,
                message: "response Content-Encoding header is not valid ASCII".into(),
            })?;
        for part in raw.split(',') {
            let token = part.trim().to_ascii_lowercase();
            if token.is_empty() || token == "identity" {
                continue;
            }
            encodings.push(token);
        }
    }
    match encodings.as_slice() {
        [] => Ok(BodyEncoding::Identity),
        [one] if one == "gzip" || one == "x-gzip" => Ok(BodyEncoding::Gzip),
        [one] if one == "deflate" => Ok(BodyEncoding::Deflate),
        other => Err(WebFetchTransportError::Transport {
            retryable: false,
            message: format!("unsupported Content-Encoding: {}", other.join(", ")),
        }),
    }
}

/// Sink that caps decompressed output at `limit` bytes and aborts the decoder
/// immediately once the bound is reached, neutralizing decompression bombs
/// without expanding the rest of the stream.
struct BoundedSink {
    buf: Vec<u8>,
    limit: usize,
    truncated: bool,
}

impl BoundedSink {
    fn new(limit: usize) -> Self {
        Self {
            buf: Vec::new(),
            limit,
            truncated: false,
        }
    }
}

impl std::io::Write for BoundedSink {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        if data.is_empty() {
            return Ok(0);
        }
        if self.buf.len() >= self.limit {
            self.truncated = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "decompressed body limit reached",
            ));
        }
        let remaining = self.limit - self.buf.len();
        if data.len() > remaining {
            self.buf.extend_from_slice(&data[..remaining]);
            self.truncated = true;
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "decompressed body limit reached",
            ));
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

enum StreamDecoder {
    Gzip(flate2::write::MultiGzDecoder<BoundedSink>),
    DeflatePending { prefix: Vec<u8>, limit: usize },
    Zlib(flate2::write::ZlibDecoder<BoundedSink>),
    RawDeflate(flate2::write::DeflateDecoder<BoundedSink>),
}

impl StreamDecoder {
    fn new(encoding: BodyEncoding, limit: usize) -> Self {
        match encoding {
            BodyEncoding::Gzip => {
                Self::Gzip(flate2::write::MultiGzDecoder::new(BoundedSink::new(limit)))
            }
            BodyEncoding::Deflate => Self::DeflatePending {
                prefix: Vec::with_capacity(2),
                limit,
            },
            BodyEncoding::Identity => unreachable!("identity bypasses StreamDecoder"),
        }
    }

    fn is_zlib_header(b0: u8, b1: u8) -> bool {
        (b0 & 0x0f) == 8 && ((u16::from(b0) << 8) | u16::from(b1)).is_multiple_of(31)
    }

    /// Feed a compressed chunk. Returns `Ok(true)` if the decoded byte limit
    /// was reached and streaming should stop immediately.
    fn write_chunk(&mut self, chunk: &[u8], label: &str) -> Result<bool, WebFetchTransportError> {
        use std::io::Write;
        if chunk.is_empty() {
            return Ok(false);
        }
        if let Self::DeflatePending { prefix, limit } = self {
            let need = 2usize.saturating_sub(prefix.len());
            let take = need.min(chunk.len());
            prefix.extend_from_slice(&chunk[..take]);
            if prefix.len() < 2 {
                return Ok(false);
            }
            let buffered = std::mem::take(prefix);
            let limit = *limit;
            let rest = &chunk[take..];
            *self = if Self::is_zlib_header(buffered[0], buffered[1]) {
                Self::Zlib(flate2::write::ZlibDecoder::new(BoundedSink::new(limit)))
            } else {
                Self::RawDeflate(flate2::write::DeflateDecoder::new(BoundedSink::new(limit)))
            };
            if self.write_chunk(&buffered, label)? {
                return Ok(true);
            }
            return self.write_chunk(rest, label);
        }

        let (result, truncated) = match self {
            Self::Gzip(dec) => {
                let res = dec.write_all(chunk);
                (res, dec.get_ref().truncated)
            }
            Self::Zlib(dec) => {
                let res = dec.write_all(chunk);
                (res, dec.get_ref().truncated)
            }
            Self::RawDeflate(dec) => {
                let res = dec.write_all(chunk);
                (res, dec.get_ref().truncated)
            }
            Self::DeflatePending { .. } => unreachable!(),
        };

        if truncated {
            return Ok(true);
        }
        result.map_err(|error| WebFetchTransportError::Transport {
            retryable: false,
            message: format!("failed to decode {label} response body: {error}"),
        })?;
        Ok(false)
    }

    fn finish(self, label: &str) -> Result<(Vec<u8>, bool), WebFetchTransportError> {
        match self {
            Self::Gzip(mut dec) => {
                if dec.get_ref().truncated {
                    return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                }
                if let Err(error) = dec.try_finish() {
                    if dec.get_ref().truncated {
                        return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                    }
                    return Err(WebFetchTransportError::Transport {
                        retryable: false,
                        message: format!("invalid {label} response stream: {error}"),
                    });
                }
                let truncated = dec.get_ref().truncated;
                Ok((std::mem::take(&mut dec.get_mut().buf), truncated))
            }
            Self::DeflatePending { prefix, limit } => {
                if prefix.is_empty() {
                    return Ok((Vec::new(), false));
                }
                let mut dec = flate2::write::DeflateDecoder::new(BoundedSink::new(limit));
                use std::io::Write;
                if let Err(error) = dec.write_all(&prefix) {
                    if dec.get_ref().truncated {
                        return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                    }
                    return Err(WebFetchTransportError::Transport {
                        retryable: false,
                        message: format!("invalid {label} response stream: {error}"),
                    });
                }
                if let Err(error) = dec.try_finish() {
                    if dec.get_ref().truncated {
                        return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                    }
                    return Err(WebFetchTransportError::Transport {
                        retryable: false,
                        message: format!("invalid {label} response stream: {error}"),
                    });
                }
                let truncated = dec.get_ref().truncated;
                Ok((std::mem::take(&mut dec.get_mut().buf), truncated))
            }
            Self::Zlib(mut dec) => {
                if dec.get_ref().truncated {
                    return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                }
                if let Err(error) = dec.try_finish() {
                    if dec.get_ref().truncated {
                        return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                    }
                    return Err(WebFetchTransportError::Transport {
                        retryable: false,
                        message: format!("invalid {label} response stream: {error}"),
                    });
                }
                let truncated = dec.get_ref().truncated;
                Ok((std::mem::take(&mut dec.get_mut().buf), truncated))
            }
            Self::RawDeflate(mut dec) => {
                if dec.get_ref().truncated {
                    return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                }
                if let Err(error) = dec.try_finish() {
                    if dec.get_ref().truncated {
                        return Ok((std::mem::take(&mut dec.get_mut().buf), true));
                    }
                    return Err(WebFetchTransportError::Transport {
                        retryable: false,
                        message: format!("invalid {label} response stream: {error}"),
                    });
                }
                let truncated = dec.get_ref().truncated;
                Ok((std::mem::take(&mut dec.get_mut().buf), truncated))
            }
        }
    }
}

async fn read_bounded_body(
    response: &mut reqwest::Response,
    encoding: BodyEncoding,
    max_body_bytes: usize,
) -> Result<(Vec<u8>, bool), WebFetchTransportError> {
    if encoding == BodyEncoding::Identity {
        let mut body = Vec::new();
        let mut body_truncated = false;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| classify_reqwest_error(&error))?
        {
            let remaining = max_body_bytes.saturating_sub(body.len());
            if chunk.len() > remaining {
                body.extend_from_slice(&chunk[..remaining]);
                body_truncated = true;
                break;
            }
            body.extend_from_slice(&chunk);
        }
        return Ok((body, body_truncated));
    }

    let label = match encoding {
        BodyEncoding::Gzip => "gzip",
        BodyEncoding::Deflate => "deflate",
        BodyEncoding::Identity => unreachable!(),
    };
    // Cap compressed wire bytes as well so an attacker cannot stream gigabytes
    // of empty compression metadata blocks without emitting decoded output.
    let max_wire_bytes = max_body_bytes.saturating_add(64 * 1024);
    let mut wire_bytes = 0usize;
    let mut decoder = StreamDecoder::new(encoding, max_body_bytes);

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| classify_reqwest_error(&error))?
    {
        wire_bytes = wire_bytes.saturating_add(chunk.len());
        if wire_bytes > max_wire_bytes {
            return Err(WebFetchTransportError::Transport {
                retryable: false,
                message: format!(
                    "compressed {label} response exceeded wire byte limit ({max_wire_bytes} bytes)"
                ),
            });
        }
        if decoder.write_chunk(&chunk, label)? {
            return decoder.finish(label);
        }
    }

    decoder.finish(label)
}

fn raw_host_without_brackets(url: &reqwest::Url) -> Result<String, WebFetchTransportError> {
    let host = url
        .host_str()
        .ok_or_else(|| WebFetchTransportError::InvalidUrl("URL is missing a host".into()))?;
    let stripped = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    Ok(stripped.to_owned())
}

fn parse_fetch_url(
    raw: &str,
    ssrf_guard: bool,
    allowed_loopback_ips: &[IpAddr],
) -> Result<reqwest::Url, WebFetchTransportError> {
    let parsed = reqwest::Url::parse(raw)
        .map_err(|error| WebFetchTransportError::InvalidUrl(error.to_string()))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(WebFetchTransportError::SsrfBlocked(format!(
            "scheme `{}` is not permitted; only http and https are allowed",
            parsed.scheme()
        )));
    }
    let host = raw_host_without_brackets(&parsed)?;
    if host.is_empty() {
        return Err(WebFetchTransportError::InvalidUrl(
            "URL host must not be empty".into(),
        ));
    }
    if ssrf_guard {
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(WebFetchTransportError::SsrfBlocked(
                "URL userinfo credentials are not permitted".into(),
            ));
        }
        let normalized = host.trim_end_matches('.');
        if normalized.eq_ignore_ascii_case("localhost")
            || normalized.to_ascii_lowercase().ends_with(".localhost")
            || normalized.eq_ignore_ascii_case("metadata.google.internal")
            || normalized.eq_ignore_ascii_case("metadata.goog")
        {
            return Err(WebFetchTransportError::SsrfBlocked(format!(
                "host `{host}` is a local or cloud-metadata hostname"
            )));
        }
        if let Ok(ip) = normalized.parse::<IpAddr>()
            && !ip_is_global(&ip)
            && !(ip.is_loopback() && allowed_loopback_ips.contains(&ip))
        {
            return Err(WebFetchTransportError::SsrfBlocked(format!(
                "IP address `{ip}` is non-global (private/loopback/link-local/reserved)"
            )));
        }
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn guarded_fetcher_blocks_ssrf_targets_with_zero_network_io() {
        // Decision table for SSRF admission:
        // S1 loopback IPv4/IPv6 + localhost + *.localhost => SsrfBlocked
        // S2 RFC1918 private + CGNAT + cloud metadata 169.254.169.254 => SsrfBlocked
        // S3 IPv6 ULA / link-local / IPv4-mapped loopback => SsrfBlocked
        // S4 non-HTTP(S) schemes + URL userinfo credential smuggling => SsrfBlocked
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_bg = hits.clone();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                hits_bg.fetch_add(1, Ordering::SeqCst);
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                    .await;
            }
        });

        let fetcher = GuardedWebFetcher::guarded(WebFetchLimits::default());
        let blocked_urls = [
            format!("http://127.0.0.1:{port}/secret"),
            format!("http://localhost:{port}/secret"),
            format!("http://sub.localhost:{port}/secret"),
            "http://[::1]/secret".to_owned(),
            "http://[::ffff:127.0.0.1]/secret".to_owned(),
            "http://169.254.169.254/latest/meta-data/".to_owned(),
            "http://metadata.google.internal/computeMetadata/v1/".to_owned(),
            "http://10.0.0.1/admin".to_owned(),
            "http://172.16.0.1/admin".to_owned(),
            "http://192.168.1.1/admin".to_owned(),
            "http://100.64.0.1/internal".to_owned(),
            "http://[fc00::1]/internal".to_owned(),
            "http://[fe80::1]/internal".to_owned(),
            "file:///etc/passwd".to_owned(),
            "gopher://1.1.1.1/x".to_owned(),
            "https://user:pass@example.com/path".to_owned(),
        ];

        for url in &blocked_urls {
            let err = fetcher
                .get(url, &[], |_| Ok(()))
                .await
                .expect_err(&format!("must block {url}"));
            assert!(
                matches!(err, WebFetchTransportError::SsrfBlocked(_)),
                "expected SsrfBlocked for {url}, got {err:?}"
            );
            assert!(!err.is_retryable(), "SSRF block must not be retryable");
        }
        assert_eq!(
            hits.load(Ordering::SeqCst),
            0,
            "zero I/O on blocked targets"
        );
    }

    #[tokio::test]
    async fn hop_by_hop_redirect_validates_every_hop_and_respects_hop_cap() {
        // R1 same-policy 302 hop succeeds and updates final_url + redirect_count;
        // R2 policy-rejected 302 hop stops BEFORE opening the target connection;
        // R3 exceeding max_redirects fails with TooManyRedirects.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let blocked_hits = Arc::new(AtomicUsize::new(0));
        let blocked_bg = blocked_hits.clone();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/start" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/dest\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    "/dest" => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 7\r\nConnection: close\r\n\r\narrived".to_owned(),
                    "/escape" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    "/forbidden" => {
                        blocked_bg.fetch_add(1, Ordering::SeqCst);
                        "HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nsecret".to_owned()
                    }
                    "/loop" => format!(
                        "HTTP/1.1 302 Found\r\nLocation: http://{addr}/loop\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    ),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_redirects: 2,
            ..Default::default()
        });

        // R1: allowed hop succeeds
        let ok = fetcher
            .get(&format!("http://{addr}/start"), &[], |hop| {
                if hop.ends_with("/dest") {
                    Ok(())
                } else {
                    Err("disallowed".into())
                }
            })
            .await
            .unwrap();
        assert_eq!(ok.status, 200);
        assert_eq!(ok.final_url, format!("http://{addr}/dest"));
        assert_eq!(ok.redirect_count, 1);
        assert_eq!(ok.body, b"arrived");

        // R2: rejected hop makes zero requests to /forbidden
        let rejected = fetcher
            .get(&format!("http://{addr}/escape"), &[], |hop| {
                if hop.ends_with("/forbidden") {
                    Err("domain/path blocked".into())
                } else {
                    Ok(())
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(
            rejected,
            WebFetchTransportError::RedirectPolicyRejected(_)
        ));
        assert_eq!(blocked_hits.load(Ordering::SeqCst), 0);

        // R3: loop hits TooManyRedirects(2)
        let too_many = fetcher
            .get(&format!("http://{addr}/loop"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert_eq!(too_many, WebFetchTransportError::TooManyRedirects(2));
    }

    #[tokio::test]
    async fn streaming_cap_and_retryable_status_classification() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 1024];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or("/");
                match path {
                    "/big" => {
                        let body = vec![b'z'; 4096];
                        let head = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(head.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                    }
                    "/429" => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    "/404" => {
                        let _ = stream
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                            .await;
                    }
                    _ => {}
                }
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_body_bytes: 128,
            ..Default::default()
        });
        let resp = fetcher
            .get(&format!("http://{addr}/big"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(resp.body.len(), 128);
        assert!(resp.body_truncated);

        let err_429 = fetcher
            .get(&format!("http://{addr}/429"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(err_429.is_retryable());

        let err_404 = fetcher
            .get(&format!("http://{addr}/404"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(!err_404.is_retryable());
    }

    #[tokio::test]
    async fn l1_multi_hop_redirects_relative_307_308_missing_location_and_reserved_ssrf_ranges() {
        // L1a: 3-hop chain (/hop1 -> relative /hop2 -> 307 /hop3 -> 200) succeeds with redirect_count=2
        // L1b: 3-hop chain where hop 3 escapes to forbidden host/path fails BEFORE opening hop 3 (0 hits on target)
        // L1c: 308 redirect missing Location returns non-retryable HttpStatus
        // L1d: reserved IPv4/IPv6 ranges (0.0.0.0/8, 198.18/15, 240/4, [::], [2001:db8::1], localhost., userinfo) blocked
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let escaped_hits = Arc::new(AtomicUsize::new(0));
        let escaped_bg = escaped_hits.clone();

        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let resp = match path {
                    "/hop1" => "HTTP/1.1 301 Moved Permanently\r\nLocation: /hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    "/hop2" => "HTTP/1.1 307 Temporary Redirect\r\nLocation: /hop3\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    "/hop3" => "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 10\r\nConnection: close\r\n\r\nthree-hops".to_owned(),
                    "/chain-a" => "HTTP/1.1 302 Found\r\nLocation: /chain-b\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    "/chain-b" => format!("HTTP/1.1 308 Permanent Redirect\r\nLocation: http://{addr}/chain-secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"),
                    "/chain-secret" => {
                        escaped_bg.fetch_add(1, Ordering::SeqCst);
                        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nleak".to_owned()
                    }
                    "/no-loc" => "HTTP/1.1 308 Permanent Redirect\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                    _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_owned(),
                };
                let _ = stream.write_all(resp.as_bytes()).await;
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_redirects: 5,
            ..Default::default()
        });

        // L1a
        let ok = fetcher
            .get(&format!("http://{addr}/hop1"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(ok.redirect_count, 2);
        assert_eq!(ok.final_url, format!("http://{addr}/hop3"));
        assert_eq!(ok.body, b"three-hops");

        // L1b: third hop rejected before dialing /chain-secret
        let escaped = fetcher
            .get(&format!("http://{addr}/chain-a"), &[], |hop| {
                if hop.ends_with("/chain-secret") {
                    Err("hop 3 blocked".into())
                } else {
                    Ok(())
                }
            })
            .await
            .unwrap_err();
        assert!(matches!(
            escaped,
            WebFetchTransportError::RedirectPolicyRejected(_)
        ));
        assert_eq!(escaped_hits.load(Ordering::SeqCst), 0);

        // L1c: missing Location
        let no_loc = fetcher
            .get(&format!("http://{addr}/no-loc"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(
            no_loc,
            WebFetchTransportError::HttpStatus {
                status: 308,
                retryable: false,
                ..
            }
        ));

        // L1d: additional reserved SSRF ranges, trailing dot, and userinfo smuggling
        let guarded = GuardedWebFetcher::guarded(WebFetchLimits::default());
        for url in [
            "http://0.0.0.0/x",
            "http://0.1.2.3/x",
            "http://198.18.0.1/bench",
            "http://240.0.0.1/reserved",
            "http://[::]/unspecified",
            "http://[2001:db8::1]/doc",
            "http://[ff02::1]/multicast",
            "http://localhost./dot",
            "http://good.example.com@127.0.0.1/smuggle",
            "https://user@example.com/only-user",
        ] {
            let err = guarded
                .get(url, &[], |_| Ok(()))
                .await
                .expect_err(&format!("L1d must block {url}"));
            assert!(
                matches!(err, WebFetchTransportError::SsrfBlocked(_)),
                "L1d {url}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn l1_slowloris_silent_headers_and_stalled_body_respect_total_timeout() {
        // Real silent TCP server: accepts connection and holds socket open without responding.
        // GuardedWebFetcher must abort within total_timeout and classify Transport(retryable=true).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _silent = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            connect_timeout: Duration::from_millis(200),
            total_timeout: Duration::from_millis(150),
            ..Default::default()
        });
        let started = std::time::Instant::now();
        let err = fetcher
            .get(&format!("http://{addr}/hang"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "must fail fast on stalled server, took {:?}",
            started.elapsed()
        );
        assert!(err.is_retryable(), "timeout must be retryable: {err:?}");
    }

    #[tokio::test]
    async fn gzip_deflate_and_decompression_bomb_are_handled_safely() {
        use flate2::Compression;
        use flate2::write::{DeflateEncoder, GzEncoder, ZlibEncoder};
        use std::io::Write;

        let plain_html = "<html><body><h1>Awaken 压缩测试</h1><p>decoded-ok</p></body></html>";
        let mut gz = GzEncoder::new(Vec::new(), Compression::default());
        gz.write_all(plain_html.as_bytes()).unwrap();
        let gz_bytes = gz.finish().unwrap();

        let mut zlib = ZlibEncoder::new(Vec::new(), Compression::default());
        zlib.write_all(b"zlib-deflate-payload").unwrap();
        let zlib_bytes = zlib.finish().unwrap();

        let mut raw_def = DeflateEncoder::new(Vec::new(), Compression::default());
        raw_def.write_all(b"raw-deflate-payload").unwrap();
        let raw_def_bytes = raw_def.finish().unwrap();

        // 8 MiB of 'A' compresses to ~8 KiB gzip bomb; must stop at max_body_bytes.
        let mut bomb = GzEncoder::new(Vec::new(), Compression::best());
        bomb.write_all(&vec![b'A'; 8 * 1024 * 1024]).unwrap();
        let bomb_bytes = bomb.finish().unwrap();
        assert!(bomb_bytes.len() < 32 * 1024);

        let saw_accept_encoding = Arc::new(std::sync::Mutex::new(String::new()));
        let saw_accept_bg = saw_accept_encoding.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/gzip" {
                    for line in req.lines() {
                        if let Some(val) = line
                            .split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
                            .map(|(_, v)| v.trim().to_owned())
                        {
                            *saw_accept_bg.lock().unwrap() = val;
                        }
                    }
                }
                let (encoding, payload): (&str, Vec<u8>) = match path {
                    "/gzip" => ("gzip", gz_bytes.clone()),
                    "/zlib" => ("deflate", zlib_bytes.clone()),
                    "/raw-deflate" => ("deflate", raw_def_bytes.clone()),
                    "/bomb" => ("gzip", bomb_bytes.clone()),
                    "/corrupt" => ("gzip", b"not-a-valid-gzip-stream".to_vec()),
                    "/unsupported" => ("br", b"pretend-brotli".to_vec()),
                    _ => ("identity", b"plain".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&payload).await;
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_body_bytes: 256,
            ..Default::default()
        });

        // 1. Gzip decoded faithfully and default Accept-Encoding advertised.
        let r_gz = fetcher
            .get(&format!("http://{addr}/gzip"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(String::from_utf8(r_gz.body).unwrap(), plain_html);
        assert!(!r_gz.body_truncated);
        assert_eq!(
            saw_accept_encoding.lock().unwrap().as_str(),
            "gzip, deflate"
        );

        // 2. Zlib-wrapped deflate (RFC 1950) and raw deflate (RFC 1951).
        let r_zlib = fetcher
            .get(&format!("http://{addr}/zlib"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r_zlib.body, b"zlib-deflate-payload");
        assert!(!r_zlib.body_truncated);

        let r_raw = fetcher
            .get(&format!("http://{addr}/raw-deflate"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r_raw.body, b"raw-deflate-payload");
        assert!(!r_raw.body_truncated);

        // 3. 8 MiB gzip decompression bomb cleanly capped at max_body_bytes (256).
        let r_bomb = fetcher
            .get(&format!("http://{addr}/bomb"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r_bomb.body.len(), 256);
        assert!(r_bomb.body.iter().all(|&b| b == b'A'));
        assert!(r_bomb.body_truncated);

        // 4. Corrupt gzip stream fails closed (non-retryable transport error).
        let err_corrupt = fetcher
            .get(&format!("http://{addr}/corrupt"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(
            err_corrupt,
            WebFetchTransportError::Transport {
                retryable: false,
                ..
            }
        ));

        // 5. Unsupported Content-Encoding fails closed instead of returning garbage.
        let err_br = fetcher
            .get(&format!("http://{addr}/unsupported"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(
            err_br,
            WebFetchTransportError::Transport {
                retryable: false,
                ref message,
            } if message.contains("unsupported Content-Encoding: br")
        ));
    }

    #[tokio::test]
    async fn compression_equivalence_classes_boundaries_multi_member_and_wire_bomb() {
        use flate2::Compression;
        use flate2::write::{GzEncoder, ZlibEncoder};
        use std::io::Write;

        // Multi-member gzip (RFC 1952 §2.2): two concatenated gzip members.
        let mut m1 = GzEncoder::new(Vec::new(), Compression::default());
        m1.write_all(b"member-one:").unwrap();
        let mut multi_gz = m1.finish().unwrap();
        let mut m2 = GzEncoder::new(Vec::new(), Compression::default());
        m2.write_all(b"member-two").unwrap();
        multi_gz.extend_from_slice(&m2.finish().unwrap());

        // Exact boundary sizes around max_body_bytes = 64: 0, 63, 64, 65.
        let gz_of = |data: &[u8]| {
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(data).unwrap();
            enc.finish().unwrap()
        };
        let gz_0 = gz_of(b"");
        let gz_63 = gz_of(&[b'x'; 63]);
        let gz_64 = gz_of(&[b'y'; 64]);
        let gz_65 = gz_of(&[b'z'; 65]);

        // 1-byte-per-write chunked zlib deflate stream (tests DeflatePending 1-byte split).
        let mut z = ZlibEncoder::new(Vec::new(), Compression::default());
        z.write_all(b"trickle-deflate-ok").unwrap();
        let trickle_zlib = z.finish().unwrap();

        // Wire-byte bomb: valid gzip header with > 70 KiB FCOMMENT padding before 0-byte body.
        // max_body_bytes = 64 => max_wire_bytes = 64 + 65536 = 65600; must fail closed.
        let mut wire_bomb = vec![0x1f, 0x8b, 0x08, 0x10, 0, 0, 0, 0, 0, 0xff]; // FCOMMENT flag
        wire_bomb.extend(std::iter::repeat_n(b'C', 70 * 1024));
        wire_bomb.push(0); // terminate comment

        let custom_accept_seen = Arc::new(std::sync::Mutex::new(String::new()));
        let custom_accept_bg = custom_accept_seen.clone();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let path = req
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                if path == "/custom-ae" {
                    for line in req.lines() {
                        if let Some(val) = line
                            .split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
                            .map(|(_, v)| v.trim().to_owned())
                        {
                            *custom_accept_bg.lock().unwrap() = val;
                        }
                    }
                }
                if path == "/trickle-deflate" {
                    let head = "HTTP/1.1 200 OK\r\nContent-Encoding: Deflate\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                    let _ = stream.write_all(head.as_bytes()).await;
                    for &byte in &trickle_zlib {
                        let frame = [b'1', b'\r', b'\n', byte, b'\r', b'\n'];
                        let _ = stream.write_all(&frame).await;
                    }
                    let _ = stream.write_all(b"0\r\n\r\n").await;
                    continue;
                }
                let (encoding, payload): (&str, Vec<u8>) = match path {
                    "/multi" => ("X-GZIP", multi_gz.clone()),
                    "/id-gz" => ("identity, GZIP", gz_63.clone()),
                    "/gz-0" => ("gzip", gz_0.clone()),
                    "/gz-63" => ("gzip", gz_63.clone()),
                    "/gz-64" => ("gzip", gz_64.clone()),
                    "/gz-65" => ("gzip", gz_65.clone()),
                    "/nested" => ("gzip, deflate", gz_63.clone()),
                    "/wire-bomb" => ("gzip", wire_bomb.clone()),
                    "/custom-ae" => ("identity", b"ok".to_vec()),
                    _ => ("identity", b"ok".to_vec()),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Encoding: {encoding}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(&payload).await;
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_body_bytes: 64,
            ..Default::default()
        });

        // Multi-member gzip + X-GZIP case-insensitive alias
        let r_multi = fetcher
            .get(&format!("http://{addr}/multi"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r_multi.body, b"member-one:member-two");
        assert!(!r_multi.body_truncated);

        // Composite "identity, GZIP"
        let r_id_gz = fetcher
            .get(&format!("http://{addr}/id-gz"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r_id_gz.body.len(), 63);
        assert!(!r_id_gz.body_truncated);

        // Exact BVA: 0, 63, 64 (not truncated), 65 (truncated to 64)
        let r0 = fetcher
            .get(&format!("http://{addr}/gz-0"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert!(r0.body.is_empty() && !r0.body_truncated);

        let r63 = fetcher
            .get(&format!("http://{addr}/gz-63"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r63.body.len(), 63);
        assert!(!r63.body_truncated);

        let r64 = fetcher
            .get(&format!("http://{addr}/gz-64"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r64.body.len(), 64);
        assert!(!r64.body_truncated);

        let r65 = fetcher
            .get(&format!("http://{addr}/gz-65"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r65.body.len(), 64);
        assert!(r65.body_truncated);

        // 1-byte chunked deflate stream exercises DeflatePending split buffering
        let r_trickle = fetcher
            .get(&format!("http://{addr}/trickle-deflate"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r_trickle.body, b"trickle-deflate-ok");
        assert!(!r_trickle.body_truncated);

        // Nested layered encoding rejected fail-closed
        let err_nested = fetcher
            .get(&format!("http://{addr}/nested"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(
            err_nested,
            WebFetchTransportError::Transport {
                retryable: false,
                ref message,
            } if message.contains("unsupported Content-Encoding")
        ));

        // Wire-byte bomb (header comment flood with 0 decoded output) rejected fail-closed
        let err_wire = fetcher
            .get(&format!("http://{addr}/wire-bomb"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(matches!(
            err_wire,
            WebFetchTransportError::Transport {
                retryable: false,
                ref message,
            } if message.contains("wire byte limit")
        ));

        // Caller-supplied Accept-Encoding header is preserved without duplication
        let _ = fetcher
            .get(
                &format!("http://{addr}/custom-ae"),
                &[("Accept-Encoding".to_owned(), "identity".to_owned())],
                |_| Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(custom_accept_seen.lock().unwrap().as_str(), "identity");
    }

    #[tokio::test]
    async fn multi_hop_slow_redirects_share_one_overall_total_timeout_budget() {
        // 4 hops each sleeping 90ms would take ~360ms total.
        // With total_timeout = 180ms shared across all hops, the request MUST
        // fail with a retryable timeout well before 360ms (unlike a buggy
        // per-hop timeout that would grant 180ms * (max_redirects + 1)).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    tokio::time::sleep(Duration::from_millis(90)).await;
                    let resp = match path {
                        "/hop0" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/hop1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/hop1" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/hop2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/hop2" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        _ => "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .to_owned(),
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            connect_timeout: Duration::from_millis(150),
            total_timeout: Duration::from_millis(180),
            max_redirects: 5,
            ..Default::default()
        });

        let started = std::time::Instant::now();
        let err = fetcher
            .get(&format!("http://{addr}/hop0"), &[], |_| Ok(()))
            .await
            .expect_err("4x90ms redirect chain must exceed shared 180ms total_timeout");
        let elapsed = started.elapsed();
        assert!(
            err.is_retryable(),
            "cross-hop timeout must remain retryable: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(340),
            "shared deadline must fire before all 4 hops finish (took {elapsed:?})"
        );
    }

    #[tokio::test]
    async fn fast_redirect_then_slowloris_body_respects_shared_total_timeout() {
        // Hop 0 redirects immediately; Hop 1 sends 200 OK headers immediately
        // then stalls body streaming. Shared total_timeout must abort the
        // stalled body cleanly as a retryable timeout.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    if path == "/start" {
                        let resp = format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/slow-body\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = stream.write_all(resp.as_bytes()).await;
                    } else {
                        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 100\r\nConnection: close\r\n\r\nhello";
                        let _ = stream.write_all(head.as_bytes()).await;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                });
            }
        });

        let fetcher = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            connect_timeout: Duration::from_millis(150),
            total_timeout: Duration::from_millis(160),
            max_redirects: 5,
            ..Default::default()
        });

        let started = std::time::Instant::now();
        let err = fetcher
            .get(&format!("http://{addr}/start"), &[], |_| Ok(()))
            .await
            .expect_err("stalled body after redirect must hit shared total_timeout");
        let elapsed = started.elapsed();
        assert!(
            err.is_retryable(),
            "stalled body timeout must be retryable: {err:?}"
        );
        assert!(
            elapsed < Duration::from_millis(800),
            "must abort well before 2s body stall (took {elapsed:?})"
        );
    }

    #[tokio::test]
    async fn redirect_limit_bva_plain_body_bva_and_full_http_status_equivalence_classes() {
        // L1 BVA + EP:
        // - max_redirects = 0 vs exact cap (2 hops) vs cap+1 (3 hops)
        // - protocol-relative redirect (//127.0.0.1:port/ok) & disallowed scheme (file://)
        // - plain identity body 4-point BVA around max_body_bytes = 64: 0, 63, 64, 65
        // - HTTP status classes: 204 empty success, retryable (408/429/500/502/503/504),
        //   non-retryable (400/401/403/404/410).
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let n = stream.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let resp = match path {
                        "/r3" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: http://{addr}/r2\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/r2" => format!(
                            "HTTP/1.1 301 Moved Permanently\r\nLocation: http://{addr}/r1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/r1" => format!(
                            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{addr}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/proto-rel" => format!(
                            "HTTP/1.1 302 Found\r\nLocation: //{addr}/ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        ),
                        "/to-file" => {
                            "HTTP/1.1 302 Found\r\nLocation: file:///etc/passwd\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_owned()
                        }
                        "/ok" => {
                            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                                .to_owned()
                        }
                        "/b0" => {
                            "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_owned()
                        }
                        "/b63" => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: 63\r\nConnection: close\r\n\r\n{}",
                            "a".repeat(63)
                        ),
                        "/b64" => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: 64\r\nConnection: close\r\n\r\n{}",
                            "b".repeat(64)
                        ),
                        "/b65" => format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: 65\r\nConnection: close\r\n\r\n{}",
                            "c".repeat(65)
                        ),
                        "/s204" => {
                            "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n".to_owned()
                        }
                        other if other.starts_with("/status/") => {
                            let code = &other["/status/".len()..];
                            format!(
                                "HTTP/1.1 {code} Status\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            )
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .to_owned(),
                    };
                    let _ = stream.write_all(resp.as_bytes()).await;
                });
            }
        });

        // 1. Redirect BVA: max_redirects = 0
        let zero_redirs = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_redirects: 0,
            ..Default::default()
        });
        assert_eq!(
            zero_redirs
                .get(&format!("http://{addr}/r1"), &[], |_| Ok(()))
                .await
                .unwrap_err(),
            WebFetchTransportError::TooManyRedirects(0)
        );

        // max_redirects = 2: 2 hops (/r2 -> /r1 -> /ok) succeeds; 3 hops (/r3) fails
        let two_redirs = GuardedWebFetcher::unguarded_for_tests(WebFetchLimits {
            max_redirects: 2,
            max_body_bytes: 64,
            ..Default::default()
        });
        let exact = two_redirs
            .get(&format!("http://{addr}/r2"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(exact.body, b"ok");
        assert_eq!(exact.redirect_count, 2);

        assert_eq!(
            two_redirs
                .get(&format!("http://{addr}/r3"), &[], |_| Ok(()))
                .await
                .unwrap_err(),
            WebFetchTransportError::TooManyRedirects(2)
        );

        // Protocol-relative redirect resolves against current scheme; file:// fails closed
        let proto = two_redirs
            .get(&format!("http://{addr}/proto-rel"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(proto.body, b"ok");

        let file_err = two_redirs
            .get(&format!("http://{addr}/to-file"), &[], |_| Ok(()))
            .await
            .unwrap_err();
        assert!(
            matches!(
                file_err,
                WebFetchTransportError::InvalidUrl(_) | WebFetchTransportError::SsrfBlocked(_)
            ),
            "redirect to file:// must fail closed: {file_err:?}"
        );

        // 2. Plain identity body 4-point BVA around max_body_bytes = 64
        for (path, expected_len, expected_trunc) in [
            ("/b0", 0usize, false),
            ("/b63", 63, false),
            ("/b64", 64, false),
            ("/b65", 64, true),
        ] {
            let r = two_redirs
                .get(&format!("http://{addr}{path}"), &[], |_| Ok(()))
                .await
                .unwrap();
            assert_eq!(r.body.len(), expected_len, "body len mismatch for {path}");
            assert_eq!(
                r.body_truncated, expected_trunc,
                "truncated flag mismatch for {path}"
            );
        }

        // 3. HTTP status equivalence classes
        let r204 = two_redirs
            .get(&format!("http://{addr}/s204"), &[], |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(r204.status, 204);
        assert!(r204.body.is_empty());

        for retryable_code in [408u16, 429, 500, 502, 503, 504] {
            let err = two_redirs
                .get(
                    &format!("http://{addr}/status/{retryable_code}"),
                    &[],
                    |_| Ok(()),
                )
                .await
                .unwrap_err();
            assert!(
                err.is_retryable(),
                "HTTP {retryable_code} must be retryable: {err:?}"
            );
        }
        for fatal_code in [400u16, 401, 403, 404, 410] {
            let err = two_redirs
                .get(&format!("http://{addr}/status/{fatal_code}"), &[], |_| {
                    Ok(())
                })
                .await
                .unwrap_err();
            assert!(
                !err.is_retryable(),
                "HTTP {fatal_code} must be non-retryable: {err:?}"
            );
        }
    }
}
