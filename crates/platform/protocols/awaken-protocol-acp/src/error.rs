// @formal surface requirement=protocol.acp.acp_normalization
// @formal reason: This source implements the repository-controlled acp product boundary and is classified
// @formal reason: against its product requirement; this link is not a formal-proof claim.
//! ACP turn-failure classification (ported from oversight-next's
//! `acp_event_source::failure_classification`, ADR-0056/0089 recognition).
//!
//! One responsibility: turn a raw ACP outcome — a structured transport error, a
//! wall-clock deadline, a refusal, or a provider quota streamed as assistant TEXT
//! — into a neutral [`AcpFailure`] the runtime surfaces as a terminal outcome
//! plus a human-readable [`AcpFailure::prompt`]. Provider-specific recognition is
//! isolated here (G12).
//!
//! **Scope note (deliberate divergence from upstream):** oversight uses this
//! taxonomy to drive credential *cooldown*, bounded stream *reconnect/resume*,
//! and budget-exempt *re-dispatch*. This port keeps only the **classification and
//! the error prompt** — it performs no rescheduling and no retry. Each class maps
//! to a terminal [`TerminationReason`]; recovery, if any, is a host policy that
//! lives above this crate, not here.

use crate::TerminationReason;

/// A raw ACP transport error reduced to the fields classification needs. Kept
/// neutral (no `agent-client-protocol` types) so it classifies the newline-JSON
/// stand-in and the official codec alike; the `real-acp` feature adds a
/// conversion from `agent_client_protocol::Error`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RawAcpError {
    /// The provider's rendered error message.
    pub message: String,
    /// Structured `errorKind` / `error_kind`, lower-cased by the caller or not.
    pub kind: Option<String>,
    /// JSON-RPC code, when the transport supplied one.
    pub code: Option<i32>,
    /// A provider-supplied retry/reset hint in seconds, when named.
    pub retry_after_secs: Option<u64>,
}

impl RawAcpError {
    /// A raw error from just a message (the common newline-JSON case).
    pub fn message(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            ..Default::default()
        }
    }

    fn kind_is(&self, needle: &str) -> bool {
        self.kind
            .as_deref()
            .is_some_and(|k| k.eq_ignore_ascii_case(needle))
    }

    fn haystack(&self) -> String {
        let mut s = self.message.to_ascii_lowercase();
        if let Some(k) = &self.kind {
            s.push(' ');
            s.push_str(&k.to_ascii_lowercase());
        }
        s
    }
}

/// The stage of the ACP session a failure occurred at. A connection drop at
/// `Prompt` is the backend cutting an in-flight turn (external unavailability); the
/// same drop at `Initialize`/`NewSession` is a launch/config fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Initialize,
    NewSession,
    Prompt,
}

/// Which credential-death sub-kind a [`AcpFailureClass::CredentialRejected`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    /// Org/account subscription disabled for this CLI (`oauth_org_not_allowed`).
    SubscriptionDisabled,
    /// The operator must re-authenticate the CLI (login/OAuth expired).
    LoginRequired,
    /// The provider rejected the credential (401/403, invalid/expired key).
    AuthenticationError,
}

impl CredentialKind {
    /// The `auth_failure:<kind>` code oversight quarantines on (kept for parity /
    /// observability; this crate does not act on it).
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            Self::SubscriptionDisabled => "auth_failure:subscription_disabled",
            Self::LoginRequired => "auth_failure:login_required",
            Self::AuthenticationError => "auth_failure:authentication_error",
        }
    }
}

/// The neutral failure class of an ACP turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcpFailureClass {
    /// A windowed-quota exhaustion — the source is unusable now.
    /// `retry_after_secs` is the provider's reset hint, when named.
    RateLimited { retry_after_secs: Option<u64> },
    /// Hard account/subscription usage-quota exhaustion (e.g. AGY individual
    /// quota banner or weekly/daily hard limit). Distinct from short transient
    /// rate limits so hosts surface `usage_limit` / `ProviderUsageLimit`.
    UsageLimit { retry_after_secs: Option<u64> },
    /// The configured model is unknown or not supported for the active account.
    ModelUnsupported,
    /// An ACP session option or configuration parameter was rejected/unadvertised.
    ConfigurationRejected,
    /// The backend cut an in-flight turn: whether the turn's effects happened
    /// is unknown (ADR-0103).
    ConnectionDropped,
    /// The provider reported itself overloaded (529 `overloaded_error`); a
    /// certain, retryable failure with the provider's hint, when named.
    Overloaded { retry_after_secs: Option<u64> },
    /// A permanent credential death that stays broken until an operator acts.
    CredentialRejected { kind: CredentialKind },
    /// A transient stream/transport interruption (429/overloaded/timeout/5xx).
    Transient,
    /// The agent refused the request (policy/guardrail).
    Refusal,
    /// The turn exceeded its wall-clock deadline and was reaped.
    Timeout,
    /// A permanent runtime failure with no more specific class.
    Permanent,
}

/// A classified ACP turn failure: the neutral class plus the raw provider message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpFailure {
    pub class: AcpFailureClass,
    /// The raw provider/adapter message, retained for logs and the prompt tail.
    pub message: String,
}

impl AcpFailure {
    fn new(class: AcpFailureClass, message: impl Into<String>) -> Self {
        Self {
            class,
            message: message.into(),
        }
    }

    /// The terminal [`TerminationReason`] this failure maps to. Rate-limit,
    /// credential, transient, and permanent are all `Error` terminations here —
    /// this crate does not retry them; a host may, above this seam.
    #[must_use]
    pub fn termination(&self) -> TerminationReason {
        match self.class {
            AcpFailureClass::Refusal => TerminationReason::Refusal,
            AcpFailureClass::Timeout => TerminationReason::TimedOut,
            _ => TerminationReason::Error,
        }
    }

    /// A human-readable error prompt for the run's surface. Explains what happened
    /// and — deliberately — that the run stopped without retrying (this crate does
    /// no rescheduling; recovery is a host concern).
    #[must_use]
    pub fn prompt(&self) -> String {
        let tail = if self.message.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.message)
        };
        match self.class {
            AcpFailureClass::RateLimited { retry_after_secs }
            | AcpFailureClass::UsageLimit { retry_after_secs } => {
                let when = match retry_after_secs {
                    Some(s) => format!(" retry after ~{s}s"),
                    None => String::new(),
                };
                format!(
                    "The model provider's quota is exhausted or the connection was \
                     cut mid-turn;{when} the run stopped without retrying.{tail}"
                )
            }
            AcpFailureClass::ModelUnsupported => {
                format!("The configured model is unknown or unsupported for this account.{tail}")
            }
            AcpFailureClass::ConfigurationRejected => {
                format!("The ACP backend rejected the configured session option or mode.{tail}")
            }
            AcpFailureClass::CredentialRejected { kind } => match kind {
                CredentialKind::SubscriptionDisabled => format!(
                    "The provider account is disabled for this agent CLI; an operator \
                     must re-enable it or switch credentials.{tail}"
                ),
                CredentialKind::LoginRequired => format!(
                    "The agent CLI needs re-authentication (login/OAuth expired); an \
                     operator must log it in again.{tail}"
                ),
                CredentialKind::AuthenticationError => {
                    format!("The provider rejected the credential (invalid or expired key).{tail}")
                }
            },
            AcpFailureClass::ConnectionDropped => format!(
                "The connection was cut mid-turn; whether the turn's effects happened is \
                 unknown and the run stopped without retrying.{tail}"
            ),
            AcpFailureClass::Overloaded { retry_after_secs } => {
                let when = match retry_after_secs {
                    Some(s) => format!(" retry after ~{s}s;"),
                    None => String::new(),
                };
                format!(
                    "The model provider is overloaded;{when} the run stopped without \
                     retrying.{tail}"
                )
            }
            AcpFailureClass::Transient => {
                format!("A transient provider/stream interruption ended the turn.{tail}")
            }
            AcpFailureClass::Refusal => {
                format!("The agent refused the request (policy/guardrail).{tail}")
            }
            AcpFailureClass::Timeout => {
                format!("The turn exceeded its wall-clock deadline and was reaped.{tail}")
            }
            AcpFailureClass::Permanent => format!("The agent turn failed.{tail}"),
        }
    }
}

/// A run wall-clock deadline was exceeded (reaped). Timeout class.
#[must_use]
pub fn deadline_exceeded(deadline_secs: u64) -> AcpFailure {
    AcpFailure::new(
        AcpFailureClass::Timeout,
        format!("ACP turn exceeded the {deadline_secs}s wall-clock deadline — failing closed"),
    )
}

/// The agent refused (policy/guardrail). Refusal class.
#[must_use]
pub fn refusal(message: impl Into<String>) -> AcpFailure {
    AcpFailure::new(AcpFailureClass::Refusal, message.into())
}

/// Classify a raw ACP transport error at `stage` into a neutral [`AcpFailure`].
/// Mirrors oversight's `acp_failure`, in the same precedence order: org-disable →
/// auth-rejection → provider quota → in-flight drop → transient → permanent.
#[must_use]
pub fn classify_error(stage: Stage, err: &RawAcpError) -> AcpFailure {
    if is_org_subscription_disabled(err) {
        return AcpFailure::new(
            AcpFailureClass::CredentialRejected {
                kind: CredentialKind::SubscriptionDisabled,
            },
            err.message.clone(),
        );
    }
    if let Some(kind) = auth_required_kind(err) {
        return AcpFailure::new(
            AcpFailureClass::CredentialRejected { kind },
            err.message.clone(),
        );
    }
    if let Some(quota) = provider_quota(err) {
        return AcpFailure::new(
            AcpFailureClass::RateLimited {
                retry_after_secs: quota.retry_after_secs,
            },
            err.message.clone(),
        );
    }
    if stage == Stage::Prompt && is_connection_drop(err) {
        return AcpFailure::new(AcpFailureClass::ConnectionDropped, err.message.clone());
    }
    if is_overloaded(err) {
        return AcpFailure::new(
            AcpFailureClass::Overloaded {
                retry_after_secs: err.retry_after_secs,
            },
            err.message.clone(),
        );
    }
    if is_transient(err) || (stage == Stage::Prompt && is_prompt_transient(err)) {
        return AcpFailure::new(AcpFailureClass::Transient, err.message.clone());
    }
    if is_model_unsupported(err) {
        return AcpFailure::new(AcpFailureClass::ModelUnsupported, err.message.clone());
    }
    if is_configuration_rejected(err) {
        return AcpFailure::new(AcpFailureClass::ConfigurationRejected, err.message.clone());
    }
    AcpFailure::new(AcpFailureClass::Permanent, err.message.clone())
}

fn is_model_unsupported(err: &RawAcpError) -> bool {
    let h = err.haystack();
    err.kind_is("model_not_found")
        || h.contains("unknown model id")
        || h.contains("model_not_found")
        || h.contains("model not found")
        || h.contains("unsupported model")
        || h.contains("model does not exist")
        || h.contains("' model is not supported")
        || h.contains("\" model is not supported")
        || h.contains("` model is not supported")
        || h.contains("requested model is not supported")
        || h.contains("this model is not supported")
}

fn is_configuration_rejected(err: &RawAcpError) -> bool {
    let h = err.haystack();
    h.contains("configured acp session option") && h.contains("was not advertised")
}

/// A HARD provider quota can arrive as assistant TEXT (`"You've hit your weekly
/// limit · resets …"`) rather than a structured error; the CLI then hangs. Detect
/// the provider's own exhaustion BANNER so the turn fails closed. Tight
/// discriminator (`"hit your … limit"`) to avoid killing an agent merely
/// *discussing* quotas. Returns a `RateLimited` failure when matched.
#[must_use]
pub fn streamed_hard_limit(assistant_text: &str) -> Option<AcpFailure> {
    let trimmed = assistant_text.trim();
    // AGY emits a standalone provider quota warning and can then report
    // end_turn. Recognize its exact banner, including unknown reset hints,
    // without treating an agent's discussion of the warning as a failure.
    if !trimmed.contains(['\n', '\r'])
        && let Some(reset) = trimmed
            .strip_prefix("⚠ ")
            .or_else(|| trimmed.strip_prefix("⚠️ "))
            .and_then(|warning| warning.strip_prefix("Individual quota reached. Please upgrade your subscription to increase your limits. Resets in "))
    {
        return Some(AcpFailure::new(
            AcpFailureClass::UsageLimit {
                retry_after_secs: agy_quota_reset_seconds(reset),
            },
            trimmed,
        ));
    }
    let lowered = assistant_text.to_ascii_lowercase();
    let banner = lowered.contains("hit your")
        && lowered.contains("limit")
        && (lowered.contains("weekly")
            || lowered.contains("session")
            || lowered.contains("usage")
            || lowered.contains("daily"));
    banner.then(|| {
        AcpFailure::new(
            AcpFailureClass::UsageLimit {
                retry_after_secs: None,
            },
            assistant_text.trim().to_string(),
        )
    })
}

fn agy_quota_reset_seconds(reset: &str) -> Option<u64> {
    let (hours, remaining) = reset.split_once('h')?;
    let (minutes, seconds) = remaining.split_once('m')?;
    let hours = hours.parse::<u64>().ok()?;
    let minutes = minutes.parse::<u64>().ok()?;
    let seconds = seconds.strip_suffix("s.")?.parse::<u64>().ok()?;
    if minutes >= 60 || seconds >= 60 {
        return None;
    }
    hours.checked_mul(3600)?.checked_add(minutes * 60 + seconds)
}

/// Some external ACP CLIs emit an upstream backend RPC error as a standalone
/// assistant text banner (e.g. `⚠ NOT_FOUND (code 404): Requested entity was
/// not found.`) followed by a normal `end_turn` instead of a JSON-RPC error
/// frame.
///
/// The matcher is strictly anchored to a single-line `⚠ <STATUS> (code <NNN>):
/// <detail>` banner so ordinary assistant prose, logs, or JSON merely *quoting*
/// a status code never triggers a false positive.
#[must_use]
pub fn streamed_provider_error(assistant_text: &str) -> Option<AcpFailure> {
    let trimmed = assistant_text.trim();
    if trimmed.is_empty() || trimmed.contains('\n') || trimmed.contains('\r') {
        return None;
    }
    let rest = trimmed
        .strip_prefix("⚠ ")
        .or_else(|| trimmed.strip_prefix("⚠️ "))?
        .trim_start();
    let (status, after_code) = rest.split_once(" (code ")?;
    if status.is_empty()
        || !status
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte == b'_')
    {
        return None;
    }
    let (code_str, detail) = after_code.split_once("): ")?;
    if code_str.len() != 3 || !code_str.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let code: u16 = code_str.parse().ok()?;
    let detail_trimmed = detail.trim();
    if detail_trimmed.is_empty() {
        return None;
    }
    let detail_lower = detail_trimmed.to_ascii_lowercase();
    let class = match (status, code) {
        ("UNAUTHENTICATED", 401) | ("PERMISSION_DENIED", 403) => {
            AcpFailureClass::CredentialRejected {
                kind: CredentialKind::AuthenticationError,
            }
        }
        ("OVERLOADED", 529) | (_, 529) => AcpFailureClass::Overloaded {
            retry_after_secs: None,
        },
        ("RESOURCE_EXHAUSTED", 429)
        | (_, 429)
        | ("UNAVAILABLE", 503)
        | ("INTERNAL", 500)
        | ("DEADLINE_EXCEEDED", 504)
        | (_, 500 | 502 | 503 | 504) => AcpFailureClass::Transient,
        ("NOT_FOUND", 404)
            if detail_lower.contains("requested entity was not found")
                || detail_lower.contains("session not found") =>
        {
            AcpFailureClass::Transient
        }
        _ => return None,
    };
    Some(AcpFailure::new(class, trimmed.to_string()))
}

// ── Recognition helpers (provider-specific, isolated here per G12) ────────────

/// JSON-RPC code Anthropic surfaces a rate/session limit through.
const ACP_RATE_LIMIT_CODE: i32 = -32603;

fn is_org_subscription_disabled(err: &RawAcpError) -> bool {
    if err.kind_is("oauth_org_not_allowed") {
        return true;
    }
    let h = err.haystack();
    h.contains("oauth_org_not_allowed") || h.contains("disabled claude subscription access")
}

fn auth_required_kind(err: &RawAcpError) -> Option<CredentialKind> {
    let h = err.haystack();
    let has = |needle: &str| err.kind_is(needle) || h.contains(needle);
    if has("login_required")
        || has("oauth_token_expired")
        || has("invalid_grant")
        || h.contains("please run /login")
        || h.contains("please log in")
        || h.contains("login required")
        || h.contains("authentication required")
        || h.contains("re-authenticate")
    {
        return Some(CredentialKind::LoginRequired);
    }
    if has("authentication_error")
        || has("permission_error")
        || has("invalid_api_key")
        || has("unauthorized")
        || has("forbidden")
        || h.contains("invalid api key")
        || h.contains("invalid x-api-key")
        || h.contains("401 unauthorized")
        || h.contains("403 forbidden")
        || h.contains("expired token")
        || h.contains("token expired")
    {
        return Some(CredentialKind::AuthenticationError);
    }
    None
}

/// A windowed-quota exhaustion (`session_limit`) — cools in oversight; here it
/// just classifies `RateLimited`. A transient `rate_limit`/`429` is NOT this —
/// it is [`is_transient`].
struct ProviderQuota {
    /// The provider may identify the exhausted window without publishing its
    /// reset time. This optional value belongs to the detected quota, rather
    /// than encoding detection itself as a nested `Option`.
    retry_after_secs: Option<u64>,
}

fn provider_quota(err: &RawAcpError) -> Option<ProviderQuota> {
    let kind_matches = err.kind_is("session_limit") || err.kind_is("session_limit_error");
    let msg = err.message.to_ascii_lowercase();
    let message_matches = msg.contains("session_limit") || msg.contains("session limit");
    let code_ok = err.code.is_none_or(|c| c == ACP_RATE_LIMIT_CODE);
    if code_ok && (kind_matches || message_matches) {
        return Some(ProviderQuota {
            retry_after_secs: err.retry_after_secs,
        });
    }
    None
}

/// The provider's own overload signal (529 `overloaded_error`).
fn is_overloaded(err: &RawAcpError) -> bool {
    err.kind_is("overloaded") || err.kind_is("overloaded_error") || {
        let message = err.message.to_ascii_lowercase();
        message.contains("overloaded")
    }
}

fn is_connection_drop(err: &RawAcpError) -> bool {
    let h = err.haystack();
    h.contains("server shut down") || h.contains("server disconnected")
}

/// Transient provider stream/transport signatures. A request-rate throttle
/// (429/`rate_limit`) is transient (bounded backoff upstream), distinct from the
/// windowed quota that cools.
fn is_transient(err: &RawAcpError) -> bool {
    const KINDS: &[&str] = &[
        "rate_limit",
        "rate_limit_error",
        "too_many_requests",
        "overloaded",
        "overloaded_error",
        "api_error",
        "timeout",
        "timeout_error",
        "stream_error",
        "network_error",
        "connection_error",
        "service_unavailable",
        "internal_server_error",
    ];
    const SIGNATURES: &[&str] = &[
        "rate limit",
        "rate_limit",
        "too many requests",
        "429",
        "stream error",
        "overloaded",
        "timed out",
        "timeout",
        "connection reset",
        "connection closed",
        "connection error",
        "network error",
        "temporarily unavailable",
        "service unavailable",
        "502",
        "503",
        "504",
        "529",
    ];
    if let Some(kind) = &err.kind {
        let k = kind.to_ascii_lowercase();
        if KINDS.iter().any(|x| *x == k) {
            return true;
        }
    }
    let h = err.haystack();
    SIGNATURES.iter().any(|sig| h.contains(sig))
}

/// Prompt-stage-only transient signatures (e.g. an upstream conversation/entity
/// vanishing mid-session). Kept out of `Initialize`/`NewSession` so a
/// permanently misconfigured model or endpoint still classifies as `Permanent`.
fn is_prompt_transient(err: &RawAcpError) -> bool {
    let h = err.haystack();
    h.contains("requested entity was not found")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(msg: &str) -> RawAcpError {
        RawAcpError::message(msg)
    }

    #[test]
    fn org_subscription_disable_is_a_credential_death() {
        let e = err("Your organization has disabled Claude subscription access for Claude Code");
        let f = classify_error(Stage::Prompt, &e);
        assert_eq!(
            f.class,
            AcpFailureClass::CredentialRejected {
                kind: CredentialKind::SubscriptionDisabled
            }
        );
        assert_eq!(f.termination(), TerminationReason::Error);
        assert!(f.prompt().contains("disabled"));
    }

    #[test]
    fn login_required_and_auth_error_split() {
        let login = classify_error(Stage::Prompt, &err("Please run /login to continue"));
        assert!(matches!(
            login.class,
            AcpFailureClass::CredentialRejected {
                kind: CredentialKind::LoginRequired
            }
        ));
        let auth = classify_error(Stage::Prompt, &err("401 Unauthorized: invalid api key"));
        assert!(matches!(
            auth.class,
            AcpFailureClass::CredentialRejected {
                kind: CredentialKind::AuthenticationError
            }
        ));
    }

    #[test]
    fn session_limit_is_rate_limited_not_transient() {
        let mut e = err("session_limit reached");
        e.retry_after_secs = Some(3600);
        let f = classify_error(Stage::Prompt, &e);
        assert_eq!(
            f.class,
            AcpFailureClass::RateLimited {
                retry_after_secs: Some(3600)
            }
        );
        assert!(f.prompt().contains("3600s"));
    }

    #[test]
    fn overload_signatures_keep_the_overloaded_class_and_hint() {
        for sig in ["overloaded", "529 overloaded"] {
            assert_eq!(
                classify_error(Stage::Prompt, &err(sig)).class,
                AcpFailureClass::Overloaded {
                    retry_after_secs: None
                },
                "message `{sig}`"
            );
        }
        let mut e = err_kind("overloaded_error");
        e.retry_after_secs = Some(7);
        assert_eq!(
            classify_error(Stage::Prompt, &e).class,
            AcpFailureClass::Overloaded {
                retry_after_secs: Some(7)
            }
        );
    }

    #[test]
    fn plain_429_is_transient() {
        let f = classify_error(Stage::Prompt, &err("HTTP 429 too many requests"));
        assert_eq!(f.class, AcpFailureClass::Transient);
    }

    #[test]
    fn connection_drop_at_prompt_is_an_unknown_outcome_but_at_init_is_permanent() {
        let drop = err("server disconnected unexpectedly");
        assert_eq!(
            classify_error(Stage::Prompt, &drop).class,
            AcpFailureClass::ConnectionDropped
        );
        // Same drop while starting the adapter is a launch fault → permanent.
        assert_eq!(
            classify_error(Stage::Initialize, &drop).class,
            AcpFailureClass::Permanent
        );
    }

    #[test]
    fn unrecognized_error_is_permanent() {
        let f = classify_error(Stage::Prompt, &err("segmentation fault in tool"));
        assert_eq!(f.class, AcpFailureClass::Permanent);
        assert_eq!(f.termination(), TerminationReason::Error);
    }

    #[test]
    fn streamed_weekly_limit_banner_detected_but_quota_discussion_is_not() {
        assert!(streamed_hard_limit("You've hit your weekly limit · resets Jun 30").is_some());
        // An agent merely discussing rate limits must NOT be killed.
        assert!(streamed_hard_limit("Here is how to handle a weekly rate limit in code").is_none());
    }

    #[test]
    fn agy_individual_quota_banner_preserves_reset_and_rejects_quoted_prose() {
        // Film #19 and #67 committed these exact standalone provider messages
        // as natural assistant completion. C1=anchored AGY quota warning,
        // C2=valid/unknown reset duration; R1=C1+valid => RateLimited with
        // seconds, R2=C1+unknown => RateLimited without a reset hint;
        // R3=quoted or multiline discussion => ordinary assistant text.
        for (text, seconds) in [
            (
                "\n⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 166h39m54s.\n",
                Some(599_994),
            ),
            (
                "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 59h57m30s.",
                Some(215_850),
            ),
            (
                "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in unknown.",
                None,
            ),
        ] {
            let failure = streamed_hard_limit(text).expect("exact AGY quota warning");
            assert_eq!(
                failure.class,
                AcpFailureClass::UsageLimit {
                    retry_after_secs: seconds
                }
            );
            assert_eq!(failure.termination(), TerminationReason::Error);
        }
        for text in [
            "The log says: ⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 166h39m54s.",
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 166h39m54s.\nThis is an example.",
            "Individual quota reached; discuss recovery in the README.",
        ] {
            assert!(streamed_hard_limit(text).is_none(), "R3 {text}");
        }
    }

    fn err_kind(kind: &str) -> RawAcpError {
        let mut e = err("an opaque provider error");
        e.kind = Some(kind.to_string());
        e
    }

    #[test]
    fn transient_message_signatures_all_classify_transient() {
        for sig in [
            "request timed out",
            "connection reset by peer",
            "connection closed",
            "service unavailable",
            "a network error occurred",
            "stream error mid-turn",
            "HTTP 502 bad gateway",
            "503 service down",
            "gateway 504",
        ] {
            assert_eq!(
                classify_error(Stage::Prompt, &err(sig)).class,
                AcpFailureClass::Transient,
                "message `{sig}` should be transient"
            );
        }
    }

    #[test]
    fn transient_kind_signatures_all_classify_transient() {
        // The kind-based branch of `is_transient` (never exercised before).
        for kind in [
            "timeout",
            "timeout_error",
            "stream_error",
            "network_error",
            "service_unavailable",
            "internal_server_error",
            "api_error",
            "too_many_requests",
        ] {
            assert_eq!(
                classify_error(Stage::Prompt, &err_kind(kind)).class,
                AcpFailureClass::Transient,
                "kind `{kind}` should be transient"
            );
        }
    }

    #[test]
    fn login_required_signatures_all_map_to_login() {
        for sig in [
            "invalid_grant",
            "oauth_token_expired",
            "please log in first",
            "you must re-authenticate",
            "login required to continue",
        ] {
            assert!(
                matches!(
                    classify_error(Stage::Prompt, &err(sig)).class,
                    AcpFailureClass::CredentialRejected {
                        kind: CredentialKind::LoginRequired
                    }
                ),
                "`{sig}` should be login-required"
            );
        }
    }

    #[test]
    fn authentication_error_signatures_all_map_to_auth_error() {
        for sig in [
            "403 forbidden",
            "expired token",
            "invalid x-api-key",
            "unauthorized request",
            "permission_error",
        ] {
            assert!(
                matches!(
                    classify_error(Stage::Prompt, &err(sig)).class,
                    AcpFailureClass::CredentialRejected {
                        kind: CredentialKind::AuthenticationError
                    }
                ),
                "`{sig}` should be an authentication error"
            );
        }
    }

    #[test]
    fn server_shut_down_at_prompt_is_a_dropped_connection() {
        assert_eq!(
            classify_error(Stage::Prompt, &err("the server shut down")).class,
            AcpFailureClass::ConnectionDropped
        );
    }

    #[test]
    fn session_limit_message_without_a_retry_is_rate_limited_with_none() {
        // Message-only quota match (no `kind`, no `retry_after`).
        let f = classify_error(Stage::Prompt, &err("session limit reached for this window"));
        assert_eq!(
            f.class,
            AcpFailureClass::RateLimited {
                retry_after_secs: None
            }
        );
    }

    #[test]
    fn each_failure_class_has_distinct_prompt_wording() {
        // The `prompt()` decision table: every class renders its own operator-facing
        // explanation, and each appends the raw message tail. Only SubscriptionDisabled
        // was covered before; the other credential kinds and the transient/timeout/
        // permanent/rate-limited-without-retry arms were not.
        let rl = AcpFailure {
            class: AcpFailureClass::RateLimited {
                retry_after_secs: None,
            },
            message: "quota gone".into(),
        };
        assert!(rl.prompt().contains("quota is exhausted"));
        assert!(rl.prompt().contains("(quota gone)"), "message tail present");
        assert!(
            !rl.prompt().contains("retry after"),
            "no retry hint without a reset: {}",
            rl.prompt()
        );

        let login = AcpFailure {
            class: AcpFailureClass::CredentialRejected {
                kind: CredentialKind::LoginRequired,
            },
            message: String::new(),
        };
        assert!(login.prompt().contains("re-authentication"));

        let auth = AcpFailure {
            class: AcpFailureClass::CredentialRejected {
                kind: CredentialKind::AuthenticationError,
            },
            message: String::new(),
        };
        assert!(auth.prompt().contains("rejected the credential"));

        let transient = AcpFailure {
            class: AcpFailureClass::Transient,
            message: String::new(),
        };
        assert!(transient.prompt().contains("transient"));

        let timeout = AcpFailure {
            class: AcpFailureClass::Timeout,
            message: String::new(),
        };
        assert!(timeout.prompt().contains("wall-clock deadline"));

        let permanent = AcpFailure {
            class: AcpFailureClass::Permanent,
            message: String::new(),
        };
        // The empty-message branch renders no ` (...)` tail.
        assert_eq!(permanent.prompt(), "The agent turn failed.");
    }

    #[test]
    fn a_session_limit_message_with_a_foreign_jsonrpc_code_is_not_rate_limited() {
        // The quota discriminator requires the JSON-RPC code to be absent or the
        // rate-limit code; a `session limit` message tagged with an unrelated code
        // must NOT classify as RateLimited (it falls through to Permanent here).
        let mut e = err("session limit reached for this window");
        e.code = Some(-32000);
        assert_eq!(
            classify_error(Stage::Prompt, &e).class,
            AcpFailureClass::Permanent,
            "a foreign code disqualifies the quota match"
        );
    }

    #[test]
    fn deadline_and_refusal_map_to_their_terminations() {
        assert_eq!(
            deadline_exceeded(120).termination(),
            TerminationReason::TimedOut
        );
        assert_eq!(refusal("blocked").termination(), TerminationReason::Refusal);
    }

    #[test]
    fn streamed_provider_error_classifies_standalone_banners_without_false_positives() {
        // Cause/effect decision table:
        // S1 standalone single-line `⚠ <STATUS> (code <NNN>): <detail>` banner -> classified AcpFailure
        // S2 normal prose, JSON, multiline markdown, or unanchored quotes mentioning 404/NOT_FOUND -> None
        // S3 Stage::Prompt vs Stage::Initialize/NewSession for "Requested entity was not found"
        for (banner, expected) in [
            (
                "⚠ NOT_FOUND (code 404): Requested entity was not found.",
                AcpFailureClass::Transient,
            ),
            (
                "   ⚠ NOT_FOUND (code 404): Requested entity was not found.   ",
                AcpFailureClass::Transient,
            ),
            (
                "⚠️ NOT_FOUND (code 404): Session not found",
                AcpFailureClass::Transient,
            ),
            (
                "⚠ UNAVAILABLE (code 503): Service temporarily unavailable",
                AcpFailureClass::Transient,
            ),
            (
                "⚠ BAD_GATEWAY (code 502): Upstream gateway reset",
                AcpFailureClass::Transient,
            ),
            (
                "⚠ DEADLINE_EXCEEDED (code 504): Request timed out",
                AcpFailureClass::Transient,
            ),
            (
                "⚠ INTERNAL (code 500): Internal error encountered.",
                AcpFailureClass::Transient,
            ),
            (
                "⚠ RESOURCE_EXHAUSTED (code 429): Quota exceeded",
                AcpFailureClass::Transient,
            ),
            (
                "⚠ OVERLOADED (code 529): Model overloaded",
                AcpFailureClass::Overloaded {
                    retry_after_secs: None,
                },
            ),
            (
                "⚠ UNAUTHENTICATED (code 401): Invalid credentials",
                AcpFailureClass::CredentialRejected {
                    kind: CredentialKind::AuthenticationError,
                },
            ),
            (
                "⚠ PERMISSION_DENIED (code 403): Access denied",
                AcpFailureClass::CredentialRejected {
                    kind: CredentialKind::AuthenticationError,
                },
            ),
        ] {
            let failure = streamed_provider_error(banner)
                .unwrap_or_else(|| panic!("S1 expected match: {banner}"));
            assert_eq!(failure.class, expected, "S1 {banner}");
            assert_eq!(failure.message, banner.trim(), "S1 trims outer whitespace");
        }

        // S2 anti-false-positive negative controls: discussing or quoting errors
        // in assistant prose, JSON, multiline output, or malformed banners must
        // never abort a turn.
        for benign in [
            "",
            "   ",
            "The API returned ⚠ NOT_FOUND (code 404): Requested entity was not found.",
            "{\"error\": \"⚠ NOT_FOUND (code 404): Requested entity was not found.\"}",
            "⚠ NOT_FOUND (code 404): Requested entity was not found.\nHere is my analysis.",
            "⚠ UNAVAILABLE (code 503): line1\r\nline2",
            "NOT_FOUND (code 404): Requested entity was not found.",
            "⚠ NOT_FOUND (code 404): custom domain entity missing",
            "⚠ not_found (code 404): Requested entity was not found.",
            "⚠ (code 503): missing status token",
            "⚠ UNAVAILABLE (code 53): two-digit code",
            "⚠ UNAVAILABLE (code 5030): four-digit code",
            "⚠ UNAVAILABLE (code abc): non-numeric code",
            "⚠ NOT_FOUND (code 404): ",
        ] {
            assert_eq!(
                streamed_provider_error(benign),
                None,
                "S2 negative control must not false-positive: {benign}"
            );
        }

        // S3 stage sensitivity for structured/raw 404 entity-not-found errors.
        let entity_not_found = err("NOT_FOUND (code 404): Requested entity was not found.");
        assert_eq!(
            classify_error(Stage::Prompt, &entity_not_found).class,
            AcpFailureClass::Transient,
            "S3 mid-prompt entity loss is transient"
        );
        assert_eq!(
            classify_error(Stage::Initialize, &entity_not_found).class,
            AcpFailureClass::Permanent,
            "S3 initialize-stage 404 stays permanent"
        );
        assert_eq!(
            classify_error(Stage::NewSession, &entity_not_found).class,
            AcpFailureClass::Permanent,
            "S3 new-session 404 stays permanent"
        );
    }

    #[test]
    fn classifies_hard_quota_account_unsupported_model_and_unadvertised_option() {
        // Film #67 cohort decision table:
        // | Rule | Raw ACP failure / banner | Expected AcpFailureClass |
        // | F1   | AGY individual quota banner | UsageLimit (not RateLimited) |
        // | F2   | Weekly/daily hard limit banner | UsageLimit (not RateLimited) |
        // | F3   | Codex account rejects model | ModelUnsupported |
        // | F4   | JSON-RPC -32602 Unknown model ID | ModelUnsupported |
        // | F5   | Unadvertised ACP session option | ConfigurationRejected |
        let agy_quota = streamed_hard_limit(
            "⚠ Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 162h39m12s.",
        )
        .expect("F1 AGY quota banner must match");
        assert!(
            matches!(
                agy_quota.class,
                AcpFailureClass::UsageLimit {
                    retry_after_secs: Some(585_552)
                }
            ),
            "F1 AGY quota must classify as UsageLimit, got {:?}",
            agy_quota.class
        );

        let weekly = streamed_hard_limit("You've hit your weekly limit · resets tomorrow")
            .expect("F2 weekly banner must match");
        assert!(
            matches!(
                weekly.class,
                AcpFailureClass::UsageLimit {
                    retry_after_secs: None
                }
            ),
            "F2 weekly limit must classify as UsageLimit, got {:?}",
            weekly.class
        );

        let codex_model = classify_error(
            Stage::Prompt,
            &err(
                "The 'gpt-6.2-sol' model is not supported when using Codex with a ChatGPT account.",
            ),
        );
        assert_eq!(
            codex_model.class,
            AcpFailureClass::ModelUnsupported,
            "F3 account-unsupported model must classify as ModelUnsupported"
        );

        let unknown_model = classify_error(
            Stage::NewSession,
            &RawAcpError {
                message:
                    "malformed agent frame: {\"code\":-32602,\"message\":\"Unknown model ID\"}"
                        .into(),
                kind: None,
                code: Some(-32602),
                retry_after_secs: None,
            },
        );
        assert_eq!(
            unknown_model.class,
            AcpFailureClass::ModelUnsupported,
            "F4 unknown model ID must classify as ModelUnsupported"
        );

        let unadvertised_opt = classify_error(
            Stage::NewSession,
            &err(
                "malformed agent frame: configured ACP session option `fast-mode` was not advertised",
            ),
        );
        assert_eq!(
            unadvertised_opt.class,
            AcpFailureClass::ConfigurationRejected,
            "F5 unadvertised ACP option must classify as ConfigurationRejected"
        );
    }

    #[test]
    fn model_unsupported_and_config_rejected_negative_controls_and_precedence() {
        // Method 2: Equivalence partitioning + adversarial negative controls +
        // classifier precedence table.
        //
        // Positive equivalence classes for ModelUnsupported:
        for (label, raw) in [
            (
                "kind_model_not_found",
                RawAcpError {
                    message: "upstream rejected request".into(),
                    kind: Some("model_not_found".into()),
                    code: None,
                    retry_after_secs: None,
                },
            ),
            (
                "single_quoted_codex",
                err("The 'gpt-6.2-sol' model is not supported for this account"),
            ),
            (
                "double_quoted",
                err("The \"gemini-9-preview\" model is not supported on this tier"),
            ),
            (
                "backtick_quoted",
                err("`claude-next` model is not supported in this region"),
            ),
            (
                "requested_model",
                err("The requested model is not supported by this provider"),
            ),
            (
                "this_model",
                err("This model is not supported with your current subscription"),
            ),
            (
                "unsupported_model",
                err("Error: unsupported model requested by client"),
            ),
            (
                "model_does_not_exist",
                err("The model does not exist or you do not have access to it"),
            ),
            ("model_not_found_text", err("model not found: gemini-4-x")),
        ] {
            assert_eq!(
                classify_error(Stage::Prompt, &raw).class,
                AcpFailureClass::ModelUnsupported,
                "positive class `{label}` must classify as ModelUnsupported"
            );
        }

        // Adversarial negative controls: mention "model" + "is not supported"
        // or "was not advertised" about features/parameters, NOT model identity.
        for (label, msg) in [
            (
                "multimodal_feature",
                "streaming multimodal model feature is not supported in this client",
            ),
            (
                "model_parameter",
                "this model parameter temperature is not supported when reasoning is enabled",
            ),
            (
                "generic_option_not_advertised",
                "custom option foo was not advertised by server",
            ),
            (
                "generic_option_rejected",
                "session option fast-mode was rejected for unrelated reason",
            ),
        ] {
            assert_eq!(
                classify_error(Stage::NewSession, &err(msg)).class,
                AcpFailureClass::Permanent,
                "negative control `{label}` must stay Permanent (no false positive)"
            );
        }

        // Precedence table: Auth > RateLimited > Transient > ModelUnsupported > ConfigurationRejected.
        let auth_beats_model = classify_error(
            Stage::Prompt,
            &RawAcpError {
                message: "401 unauthorized: unknown model id".into(),
                kind: None,
                code: Some(401),
                retry_after_secs: None,
            },
        );
        assert!(
            matches!(
                auth_beats_model.class,
                AcpFailureClass::CredentialRejected { .. }
            ),
            "401 auth rejection must outrank ModelUnsupported, got {:?}",
            auth_beats_model.class
        );

        let quota_beats_model = classify_error(
            Stage::Prompt,
            &RawAcpError {
                message: "session_limit reached: this model is not supported while quota exhausted"
                    .into(),
                kind: Some("session_limit".into()),
                code: None,
                retry_after_secs: Some(15),
            },
        );
        assert!(
            matches!(quota_beats_model.class, AcpFailureClass::RateLimited { .. }),
            "provider session_limit must outrank ModelUnsupported, got {:?}",
            quota_beats_model.class
        );

        let transient_beats_model = classify_error(
            Stage::Prompt,
            &RawAcpError {
                message: "503 service unavailable: this model is not supported temporarily".into(),
                kind: None,
                code: Some(503),
                retry_after_secs: None,
            },
        );
        assert_eq!(
            transient_beats_model.class,
            AcpFailureClass::Transient,
            "503 transient must outrank ModelUnsupported"
        );

        let model_beats_config = classify_error(
            Stage::NewSession,
            &err("unknown model id; configured ACP session option `model` was not advertised"),
        );
        assert_eq!(
            model_beats_config.class,
            AcpFailureClass::ModelUnsupported,
            "ModelUnsupported must outrank ConfigurationRejected"
        );
    }
}
