//! Shared safe outbound HTTP boundary for server-side callbacks.
//!
//! Guarded callback admission requires HTTPS and rejects private IP literals.
//! Callback requests pin only globally-routable addresses and never follow
//! redirects, closing DNS-rebinding and redirect-based SSRF paths. Protocol and
//! webhook adapters own payloads/retries; this crate owns only transport safety
//! and the common HTTP retry classification.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use async_trait::async_trait;

mod client;
#[cfg(feature = "kubernetes")]
mod kubernetes;
mod web_fetch;

#[cfg(feature = "kubernetes")]
pub use kubernetes::{
    kubernetes_client_with_verified_absence, kubernetes_control_client, kubernetes_streaming_client,
};

pub use client::{
    BaseUrlRejected, DEFAULT_CONNECT_TIMEOUT, ExternalHttpClient, HttpMethod, HttpReply,
    InternalHttpClient, JsonRequest, TransportDeadline, TransportError,
    internal_http_client_builder, normalize_http_base_url, rustls_client_builder,
    target_is_loopback,
};
pub use web_fetch::{
    DEFAULT_MAX_WEB_FETCH_BYTES, DEFAULT_MAX_WEB_FETCH_REDIRECTS, DEFAULT_WEB_FETCH_ACCEPT,
    DEFAULT_WEB_FETCH_TIMEOUT, DEFAULT_WEB_FETCH_USER_AGENT, GuardedWebFetcher, WebFetchLimits,
    WebFetchResponse, WebFetchTransportError,
};

#[cfg(feature = "blocking")]
pub use client::internal_blocking_http_client_builder;

/// Select the one process-wide provider before constructing a rustls-backed
/// HTTP client. Full workspace feature unification may compile more than one
/// provider, so transport adapters must not rely on implicit selection.
pub fn install_rustls_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Why a server-side callback URL was rejected at admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlRejected {
    NotHttps,
    Malformed,
    PrivateHost,
}

impl std::fmt::Display for UrlRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotHttps => "endpoint url must use https",
            Self::Malformed => "endpoint url is malformed",
            Self::PrivateHost => "endpoint url points at a private or loopback host",
        })
    }
}

impl std::error::Error for UrlRejected {}

/// Validate the stable URL shape before it is stored. DNS is intentionally
/// checked again and pinned at request time by [`GuardedHttpSender`].
pub fn validate_endpoint_url(url: &str) -> Result<(), UrlRejected> {
    let parsed = reqwest::Url::parse(url).map_err(|_| UrlRejected::Malformed)?;
    if parsed.scheme() != "https" {
        return Err(UrlRejected::NotHttps);
    }
    let host = parsed.host_str().ok_or(UrlRejected::Malformed)?;
    // `Url::host_str` preserves brackets around an IPv6 literal; remove only
    // those parser-validated delimiters before classifying the address.
    let dns_host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host)
        .trim_end_matches('.');
    if dns_host.eq_ignore_ascii_case("localhost")
        || dns_host.to_ascii_lowercase().ends_with(".localhost")
    {
        return Err(UrlRejected::PrivateHost);
    }
    if let Ok(ip) = dns_host.parse::<IpAddr>()
        && !ip_is_global(&ip)
    {
        return Err(UrlRejected::PrivateHost);
    }
    Ok(())
}

fn ip_is_global(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_global_v4(v4),
        IpAddr::V6(v6) => is_global_v6(v6),
    }
}

fn is_global_v4(v4: &Ipv4Addr) -> bool {
    let [a, b, c, d] = v4.octets();
    let this_network = a == 0;
    let cgnat = a == 100 && (b & 0xc0) == 0x40;
    let protocol_assignments = a == 192 && b == 0 && c == 0 && !matches!(d, 9 | 10);
    let benchmarking = a == 198 && matches!(b, 18 | 19);
    let reserved = a >= 240;
    !(v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || v4.is_documentation()
        || this_network
        || cgnat
        || protocol_assignments
        || benchmarking
        || reserved)
}

fn is_global_v6(v6: &Ipv6Addr) -> bool {
    if let Some(mapped) = v6.to_ipv4_mapped() {
        return is_global_v4(&mapped);
    }
    let segments = v6.segments();
    // Deprecated IPv4-compatible IPv6 (`::a.b.c.d`, RFC 4291) can bypass naive
    // v6 checks on dual-stack resolvers; treat all non-loopback/non-unspecified
    // entries via `is_global_v4` (and reject private embedded IPv4).
    if matches!(segments, [0, 0, 0, 0, 0, 0, hi, lo] if !(hi == 0 && lo <= 1)) {
        let embedded = Ipv4Addr::from(((u32::from(segments[6])) << 16) | u32::from(segments[7]));
        return is_global_v4(&embedded);
    }
    // RFC 6052 well-known NAT64 prefix `64:ff9b::/96` translates directly to
    // the embedded IPv4 destination (e.g. `64:ff9b::169.254.169.254`).
    if matches!(segments, [0x0064, 0xff9b, 0, 0, 0, 0, _, _]) {
        let embedded = Ipv4Addr::from(((u32::from(segments[6])) << 16) | u32::from(segments[7]));
        return is_global_v4(&embedded);
    }
    let segment = segments[0];
    let unique_local = (segment & 0xfe00) == 0xfc00;
    let link_local = (segment & 0xffc0) == 0xfe80;
    let local_nat64 = matches!(segments, [0x0064, 0xff9b, 0x0001, ..]);
    let teredo = matches!(segments, [0x2001, 0x0000, ..]);
    let documentation = matches!(segments, [0x2001, 0x0db8, ..] | [0x3fff, ..]);
    let six_to_four = segment == 0x2002;
    let segment_routing = segment == 0x5f00;
    !(v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || unique_local
        || link_local
        || local_nat64
        || teredo
        || documentation
        || six_to_four
        || segment_routing)
}

/// HTTP responses worth retrying. Transport errors are retryable separately.
#[must_use]
pub fn status_is_retryable(code: u16) -> bool {
    matches!(code, 408 | 425 | 429) || (500..600).contains(&code)
}

#[async_trait]
pub trait HttpSender: Send + Sync {
    async fn post(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        body: String,
    ) -> Result<u16, String>;
}

/// HTTPS sender with delivery-time resolve-and-pin SSRF protection.
pub struct GuardedHttpSender {
    client: reqwest::Client,
    guard: bool,
    timeout: Duration,
}

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);

impl GuardedHttpSender {
    #[must_use]
    pub fn guarded() -> Self {
        Self::build(DEFAULT_TIMEOUT, true)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_timeout(timeout: Duration) -> Self {
        Self::build(timeout, false)
    }

    fn build(timeout: Duration, guard: bool) -> Self {
        install_rustls_crypto_provider();
        Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(timeout)
                .build()
                .expect("outbound HTTP client builds"),
            guard,
            timeout,
        }
    }

    async fn pinned_client(&self, url: &str) -> Result<reqwest::Client, String> {
        let parsed = reqwest::Url::parse(url).map_err(|error| error.to_string())?;
        if parsed.scheme() != "https" {
            return Err("endpoint must use https".into());
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| "endpoint has no host".to_string())?
            .to_string();
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addresses = resolve_global(&host, port).await?;
        install_rustls_crypto_provider();
        reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(client::DEFAULT_CONNECT_TIMEOUT)
            .timeout(self.timeout)
            .pool_idle_timeout(Duration::from_secs(60))
            .tcp_keepalive(Duration::from_secs(30))
            .resolve_to_addrs(&host, &addresses)
            .build()
            .map_err(|error| error.to_string())
    }
}

async fn resolve_global(host: &str, port: u16) -> Result<Vec<SocketAddr>, String> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !ip_is_global(&ip) {
            return Err(format!("endpoint {host} is a private/loopback address"));
        }
        return Ok(vec![SocketAddr::new(ip, port)]);
    }
    let safe = tokio::time::timeout(
        client::DEFAULT_CONNECT_TIMEOUT,
        tokio::net::lookup_host((host, port)),
    )
    .await
    .map_err(|_| format!("DNS lookup timed out for {host}:{port}"))?
    .map_err(|error| error.to_string())?
    .filter(|address| ip_is_global(&address.ip()))
    .collect::<Vec<_>>();
    if safe.is_empty() {
        Err(format!(
            "endpoint {host} resolves only to private/loopback addresses"
        ))
    } else {
        Ok(safe)
    }
}

#[async_trait]
impl HttpSender for GuardedHttpSender {
    async fn post(
        &self,
        url: &str,
        headers: Vec<(String, String)>,
        body: String,
    ) -> Result<u16, String> {
        let client = if self.guard {
            self.pinned_client(url).await?
        } else {
            self.client.clone()
        };
        let mut request = client.post(url).body(body);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        request
            .send()
            .await
            .map(|response| response.status().as_u16())
            .map_err(|error| error.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rustls_provider_selection_is_process_wide_and_idempotent() {
        // Cause/effect decision table: C1 a full feature graph compiles both
        // rustls providers and none is selected => the shared transport authority
        // installs ring before client construction; C2 the shared authority has
        // already run or a concurrent caller wins => reuse the one process choice.
        // R1 C1 => a provider is present; R2 C2 => the exact process choice is
        // retained and no parallel selector or registry is created.
        // Security-patch qualification: C3 rustls >=0.23.46 with the same
        // provider feature graph => R1/R2 still hold. Existing URL, DNS pinning,
        // redirect and deadline tests cover unaffected transport admission;
        // upstream owns TLS session secrecy/ECH/Brotli/key-share regressions.
        install_rustls_crypto_provider();
        let first = rustls::crypto::CryptoProvider::get_default().expect("R1");
        install_rustls_crypto_provider();
        let repeated = rustls::crypto::CryptoProvider::get_default().expect("R2");
        assert!(std::sync::Arc::ptr_eq(first, repeated), "R2");
    }

    #[test]
    fn admission_covers_scheme_authority_and_private_host_partition() {
        // Cause/effect table: R1 HTTPS+public => admit; R2 non-HTTPS/malformed
        // => reject; R3 HTTPS+private/loopback/metadata => reject. Userinfo is
        // removed before the real host is classified.
        for url in [
            "https://hooks.example.com/ingest",
            "https://api.example.com:8443/hook",
            "https://[2606:4700:4700::1111]/hook",
            "https://user:pass@hooks.example.com/ingest",
            // Positive boundary cases killing SSRF predicate mutants (&& vs ||,
            // shift/mask operators, protocol-assignment exceptions):
            "https://1.1.1.1/public",
            "https://1.64.0.1/public-second-octet-64",
            "https://1.18.0.1/public-second-octet-18",
            "https://100.0.0.1/below-cgnat",
            "https://100.128.0.1/above-cgnat",
            "https://192.0.0.9/pcp-anycast-allowed",
            "https://192.0.0.10/pcp-anycast-allowed",
            "https://192.1.0.1/public-192",
            "https://192.0.1.1/public-192-0-1",
            "https://198.20.0.1/above-benchmarking",
            "https://[::1.1.1.1]/v4-compat-public",
            "https://[64:ff9b::1.1.1.1]/nat64-public",
        ] {
            assert_eq!(validate_endpoint_url(url), Ok(()), "{url}");
        }
        for url in [
            "http://example.com",
            "file:///etc/passwd",
            "not a url",
            "https://example.com:bad-port/hook",
            "https://[::1/hook",
        ] {
            assert!(validate_endpoint_url(url).is_err(), "{url}");
        }
        for url in [
            "https://127.0.0.1/admin",
            "https://localhost/admin",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.5/internal",
            "https://[::1]/x",
            "https://[::]/v6-unspecified",
            "https://[ff02::1]/v6-multicast",
            "https://[2002::1]/v6-6to4",
            "https://[5f00::1]/v6-srv6",
            "https://[fd00::1]/x",
            "https://[::ffff:127.0.0.1]/x",
            "https://service.localhost/x",
            "https://0.0.0.0/v4-unspecified",
            "https://0.1.2.3/x",
            "https://192.0.0.1/protocol-assignments",
            "https://192.0.2.1/v4-documentation",
            "https://198.18.0.1/x",
            "https://198.19.0.1/benchmarking-upper",
            "https://224.0.0.1/v4-multicast",
            "https://240.0.0.1/v4-reserved",
            "https://255.255.255.255/v4-broadcast",
            "https://[2001:db8::1]/x",
            "https://public.example.com@127.0.0.1/steal",
            // Non-LLM F10 adversarial SSRF IPv4/IPv6 bypass vectors:
            "https://100.64.0.1/cgnat",
            "https://100.127.255.254/cgnat-upper",
            "https://[fc00::1]/ula",
            "https://[fe80::1]/link-local",
            "https://[::ffff:169.254.169.254]/v4-mapped-imds",
            "https://[::127.0.0.1]/v4-compat-loopback",
            "https://[::169.254.169.254]/v4-compat-imds",
            "https://[64:ff9b::127.0.0.1]/nat64-loopback",
            "https://[64:ff9b::169.254.169.254]/nat64-imds",
            "https://[64:ff9b:1::1]/local-nat64",
            "https://[2001:0::1]/teredo",
        ] {
            assert_eq!(
                validate_endpoint_url(url),
                Err(UrlRejected::PrivateHost),
                "{url}"
            );
        }
    }

    #[test]
    fn status_partition_is_total_at_retry_boundaries() {
        // R1 timeout/early/rate-limit/server => retry; R2 every other status =>
        // terminal. Success is classified by the caller before this predicate.
        for status in [408, 425, 429, 500, 599] {
            assert!(status_is_retryable(status), "{status}");
        }
        for status in [200, 299, 300, 400, 404, 422, 600] {
            assert!(!status_is_retryable(status), "{status}");
        }
    }

    #[tokio::test]
    async fn delivery_time_guard_rejects_private_resolution_and_non_https() {
        // R1 public literal resolves to itself; R2 private literal/name produces
        // no connect target; R3 non-HTTPS is rejected before a request.
        assert_eq!(
            resolve_global("1.1.1.1", 443).await.unwrap(),
            vec!["1.1.1.1:443".parse::<SocketAddr>().unwrap()]
        );
        for host in ["127.0.0.1", "169.254.169.254", "10.0.0.5", "localhost"] {
            assert!(resolve_global(host, 443).await.is_err(), "{host}");
        }
        let sender = GuardedHttpSender::guarded();
        assert!(
            sender
                .post("https://127.0.0.1:9/hook", vec![], "{}".into())
                .await
                .is_err()
        );
        assert!(
            sender
                .post("http://example.com/hook", vec![], "{}".into())
                .await
                .is_err()
        );
    }
}
