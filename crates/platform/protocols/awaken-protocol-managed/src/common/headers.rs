// @formal entrypoint management_http.idempotency_key_admission_is_exact_and_fail_closed
//! Canonical public Managed API header vocabulary.

use axum::http::HeaderMap;

pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// One official protocol capability selector. SDK package versions are
/// telemetry and never select server behavior; only these wire tokens do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedCapability {
    ManagedAgents,
    Files,
    Skills,
    Memory,
    UserProfilesLegacy,
    UserProfilesCurrent,
    UserProfilesExternal,
    PlatformEfsAttestation,
    GoogleManagedDataControls,
    Dreams,
    TunnelsLegacy,
    TunnelsCurrent,
}

impl ManagedCapability {
    pub const ALL: [Self; 12] = [
        Self::ManagedAgents,
        Self::Files,
        Self::Skills,
        Self::Memory,
        Self::UserProfilesLegacy,
        Self::UserProfilesCurrent,
        Self::UserProfilesExternal,
        Self::PlatformEfsAttestation,
        Self::GoogleManagedDataControls,
        Self::Dreams,
        Self::TunnelsLegacy,
        Self::TunnelsCurrent,
    ];

    #[must_use]
    pub const fn id(self) -> &'static str {
        match self {
            Self::ManagedAgents => "managed_agents",
            Self::Files => "files",
            Self::Skills => "skills",
            Self::Memory => "memory",
            Self::UserProfilesLegacy => "user_profiles_legacy",
            Self::UserProfilesCurrent => "user_profiles_current",
            Self::UserProfilesExternal => "user_profiles_external",
            Self::PlatformEfsAttestation => "platform_efs_attestation",
            Self::GoogleManagedDataControls => "google_managed_data_controls",
            Self::Dreams => "dreams",
            Self::TunnelsLegacy => "tunnels_legacy",
            Self::TunnelsCurrent => "tunnels_current",
        }
    }

    #[must_use]
    pub const fn beta(self) -> &'static str {
        match self {
            Self::ManagedAgents => "managed-agents-2026-04-01",
            Self::Files => "files-api-2025-04-14",
            Self::Skills => "skills-2025-10-02",
            Self::Memory => "agent-memory-2026-07-22",
            Self::UserProfilesLegacy => "user-profiles-2026-03-24",
            Self::UserProfilesCurrent => "user-profiles-2026-08-18",
            Self::UserProfilesExternal => "user-profiles-2026-09-04",
            Self::PlatformEfsAttestation => "platform-efs-attestation-2026-11-05",
            Self::GoogleManagedDataControls => "google-managed-data-controls-2026-09-01",
            Self::Dreams => "dreaming-2026-04-21",
            Self::TunnelsLegacy => "mcp-tunnels-2026-05-19",
            Self::TunnelsCurrent => "mcp-tunnels-2026-06-22",
        }
    }
}

pub const MANAGED_BETA: &str = ManagedCapability::ManagedAgents.beta();
pub const SKILLS_BETA: &str = ManagedCapability::Skills.beta();
pub const MEMORY_BETA: &str = ManagedCapability::Memory.beta();
pub const USER_PROFILES_BETA: &str = ManagedCapability::UserProfilesLegacy.beta();
pub const PLATFORM_EFS_ATTESTATION_BETA: &str = ManagedCapability::PlatformEfsAttestation.beta();
pub const GOOGLE_MANAGED_DATA_CONTROLS_BETA: &str =
    ManagedCapability::GoogleManagedDataControls.beta();
pub const DREAMING_BETA: &str = ManagedCapability::Dreams.beta();
pub const LEGACY_TUNNELS_BETA: &str = ManagedCapability::TunnelsLegacy.beta();
pub const TUNNELS_BETA: &str = ManagedCapability::TunnelsCurrent.beta();

#[must_use]
pub(crate) fn has_capability(headers: &HeaderMap, capability: ManagedCapability) -> bool {
    headers
        .get_all("anthropic-beta")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim() == capability.beta())
}

const MAX_IDEMPOTENCY_KEY_BYTES: usize = 255;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IdempotencyKeyScan {
    /// No byte other than an allowed ASCII space has been observed.
    Blank,
    /// At least one visible non-space ASCII byte has been observed.
    Graphic,
    /// A control or non-ASCII byte has been observed. This state is absorbing.
    Invalid,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum IdempotencyKeyAdmission {
    Accepted,
    EmptyOrBlank,
    TooLong,
    InvalidByte,
}

/// One total transition for the byte-level admission language. Keeping this
/// independent of `HeaderValue` makes the product rule directly model
/// checkable; HTTP parsing remains an adapter assumption around this kernel.
#[must_use]
fn scan_idempotency_key_byte(state: IdempotencyKeyScan, byte: u8) -> IdempotencyKeyScan {
    if state == IdempotencyKeyScan::Invalid || !(0x20..=0x7e).contains(&byte) {
        IdempotencyKeyScan::Invalid
    } else if state == IdempotencyKeyScan::Graphic || byte != b' ' {
        IdempotencyKeyScan::Graphic
    } else {
        IdempotencyKeyScan::Blank
    }
}

/// Reject precisely the lengths outside the product's 1..=255 byte domain.
#[must_use]
const fn idempotency_key_length_rejection(length: usize) -> Option<IdempotencyKeyAdmission> {
    if length == 0 {
        Some(IdempotencyKeyAdmission::EmptyOrBlank)
    } else if length > MAX_IDEMPOTENCY_KEY_BYTES {
        Some(IdempotencyKeyAdmission::TooLong)
    } else {
        None
    }
}

#[must_use]
const fn idempotency_key_scan_admission(scan: IdempotencyKeyScan) -> IdempotencyKeyAdmission {
    match scan {
        IdempotencyKeyScan::Blank => IdempotencyKeyAdmission::EmptyOrBlank,
        IdempotencyKeyScan::Graphic => IdempotencyKeyAdmission::Accepted,
        IdempotencyKeyScan::Invalid => IdempotencyKeyAdmission::InvalidByte,
    }
}

/// Decide the exact repository-owned admission language: one to 255 visible
/// ASCII bytes with at least one non-space byte. The scan does not normalize or
/// trim the key, so an accepted key retains its wire identity exactly.
#[must_use]
fn idempotency_key_admission(bytes: &[u8]) -> IdempotencyKeyAdmission {
    if let Some(rejection) = idempotency_key_length_rejection(bytes.len()) {
        return rejection;
    }
    let scan = bytes
        .iter()
        .copied()
        .fold(IdempotencyKeyScan::Blank, scan_idempotency_key_byte);
    idempotency_key_scan_admission(scan)
}

/// Parse the shared mutation replay header once for Managed and Awaken-owned
/// control commands. The caller owns its protocol-specific error envelope.
pub fn parse_idempotency_key_header(
    headers: &axum::http::HeaderMap,
) -> Result<Option<String>, &'static str> {
    let Some(value) = headers.get("idempotency-key") else {
        return Ok(None);
    };
    let key = value
        .to_str()
        .map_err(|_| "Idempotency-Key must be visible ASCII")?;
    match idempotency_key_admission(key.as_bytes()) {
        IdempotencyKeyAdmission::Accepted => Ok(Some(key.to_owned())),
        IdempotencyKeyAdmission::EmptyOrBlank | IdempotencyKeyAdmission::TooLong => {
            Err("Idempotency-Key must contain 1 to 255 characters")
        }
        IdempotencyKeyAdmission::InvalidByte => Err("Idempotency-Key must be visible ASCII"),
    }
}

#[cfg(kani)]
fn arbitrary_idempotency_key_scan(bits: u8) -> IdempotencyKeyScan {
    match bits % 3 {
        0 => IdempotencyKeyScan::Blank,
        1 => IdempotencyKeyScan::Graphic,
        _ => IdempotencyKeyScan::Invalid,
    }
}

/// Proves the complete terminal policy independently of iteration: precisely
/// lengths 1..=255 proceed to scanning, and only the `Graphic` summary admits.
#[cfg(kani)]
/// @obligation management_http.idempotency_key_admission_is_exact_and_fail_closed
/// @kani profile=solver-kissat-v1 tier=nightly
#[kani::proof]
fn idempotency_key_length_and_summary_policy_is_exact() {
    let length: usize = kani::any();
    let scan = arbitrary_idempotency_key_scan(kani::any());
    let length_rejection = idempotency_key_length_rejection(length);
    let scan_admission = idempotency_key_scan_admission(scan);

    assert_eq!(
        length_rejection.is_none(),
        (1..=MAX_IDEMPOTENCY_KEY_BYTES).contains(&length)
    );
    assert_eq!(
        scan_admission == IdempotencyKeyAdmission::Accepted,
        scan == IdempotencyKeyScan::Graphic
    );
    assert_eq!(
        scan_admission == IdempotencyKeyAdmission::InvalidByte,
        scan == IdempotencyKeyScan::Invalid
    );
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use axum::http::{HeaderMap, HeaderValue};

    use super::*;

    fn headers_with(value: HeaderValue) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("idempotency-key", value);
        headers
    }

    #[test]
    fn capability_selection_has_one_parser_for_repeated_and_joined_headers() {
        // Cause/effect graph: C1 one exact token, C2 comma-joined tokens, C3
        // repeated fields, C4 substring/unknown token. Effects: E1 the typed
        // capability is selected; E2 it is not selected. Decision table:
        // R1 C1/C2/C3 containing the exact token -> E1; R2 C4 -> E2. Keeping
        // this parser here prevents route and resource adapters from drifting.
        let mut headers = HeaderMap::new();
        headers.append(
            "anthropic-beta",
            HeaderValue::from_static("future-beta, skills-2025-10-02"),
        );
        headers.append(
            "anthropic-beta",
            HeaderValue::from_static("managed-agents-2026-04-01"),
        );
        assert!(has_capability(&headers, ManagedCapability::Skills), "R1");
        assert!(
            has_capability(&headers, ManagedCapability::ManagedAgents),
            "R1"
        );
        assert!(!has_capability(&headers, ManagedCapability::Files), "R2");

        let mut substring = HeaderMap::new();
        substring.insert(
            "anthropic-beta",
            HeaderValue::from_static("prefix-skills-2025-10-02"),
        );
        assert!(!has_capability(&substring, ManagedCapability::Skills), "R2");
    }

    #[test]
    fn capability_registry_has_unique_intent_and_wire_selectors() {
        // Cause/effect graph: every protocol capability contributes one intent
        // id and one official selector. Duplicate ids would collapse generated
        // evidence; duplicate selectors would make distinct behavior appear
        // selectable by the same wire fact. Both fail at the single registry.
        let ids = ManagedCapability::ALL
            .into_iter()
            .map(ManagedCapability::id)
            .collect::<BTreeSet<_>>();
        let betas = ManagedCapability::ALL
            .into_iter()
            .map(ManagedCapability::beta)
            .collect::<BTreeSet<_>>();
        assert_eq!(ids.len(), ManagedCapability::ALL.len());
        assert_eq!(betas.len(), ManagedCapability::ALL.len());
    }

    #[test]
    fn idempotency_key_adapter_preserves_missing_and_accepted_wire_identity() {
        assert_eq!(parse_idempotency_key_header(&HeaderMap::new()), Ok(None));

        let key = " replay /:_-.09~ ";
        assert_eq!(
            parse_idempotency_key_header(&headers_with(HeaderValue::from_static(key))),
            Ok(Some(key.to_owned()))
        );
    }

    #[test]
    fn idempotency_key_adapter_enforces_exact_length_boundaries() {
        let maximum = "k".repeat(MAX_IDEMPOTENCY_KEY_BYTES);
        assert_eq!(
            parse_idempotency_key_header(&headers_with(
                HeaderValue::from_str(&maximum).expect("visible ASCII header")
            )),
            Ok(Some(maximum))
        );

        let overlong = "k".repeat(MAX_IDEMPOTENCY_KEY_BYTES + 1);
        assert_eq!(
            parse_idempotency_key_header(&headers_with(
                HeaderValue::from_str(&overlong).expect("visible ASCII header")
            )),
            Err("Idempotency-Key must contain 1 to 255 characters")
        );
    }

    #[test]
    fn idempotency_key_admission_fails_closed_for_blank_and_invalid_bytes() {
        for blank in ["", " ", "    "] {
            assert_eq!(
                parse_idempotency_key_header(&headers_with(
                    HeaderValue::from_str(blank).expect("legal HTTP header")
                )),
                Err("Idempotency-Key must contain 1 to 255 characters")
            );
        }

        for byte in u8::MIN..=u8::MAX {
            let admitted = idempotency_key_admission(&[byte]);
            assert_eq!(
                admitted == IdempotencyKeyAdmission::Accepted,
                (0x21..=0x7e).contains(&byte),
                "unexpected singleton admission for byte {byte:#04x}"
            );
        }

        let non_ascii = HeaderValue::from_bytes(&[0x80]).expect("obs-text header value");
        assert_eq!(
            parse_idempotency_key_header(&headers_with(non_ascii)),
            Err("Idempotency-Key must be visible ASCII")
        );
    }
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const EVERY_SCAN: [IdempotencyKeyScan; 3] = [
        IdempotencyKeyScan::Blank,
        IdempotencyKeyScan::Graphic,
        IdempotencyKeyScan::Invalid,
    ];

    const fn listed_scan(scan: IdempotencyKeyScan) -> usize {
        match scan {
            IdempotencyKeyScan::Blank => 0,
            IdempotencyKeyScan::Graphic => 1,
            IdempotencyKeyScan::Invalid => 2,
        }
    }

    #[test]
    fn every_idempotency_key_scan_is_listed_once() {
        for (index, scan) in EVERY_SCAN.into_iter().enumerate() {
            assert_eq!(listed_scan(scan), index);
        }
    }

    /// Exhausts every prior summary and every byte. This is the inductive step for
    /// arbitrary finite keys: invalid is absorbing, while `Graphic` is reached
    /// exactly when all bytes are visible and one byte is not an ASCII space.
    /// @exhaustive IdempotencyKeyScan(3) x u8(256) = 768
    /// @obligation management_http.idempotency_key_admission_is_exact_and_fail_closed
    #[test]
    fn idempotency_key_scan_transition_is_exact_and_invalid_absorbing() {
        for state in EVERY_SCAN {
            for byte in u8::MIN..=u8::MAX {
                let next = scan_idempotency_key_byte(state, byte);
                let visible = (0x20..=0x7e).contains(&byte);

                assert_eq!(
                    next == IdempotencyKeyScan::Invalid,
                    state == IdempotencyKeyScan::Invalid || !visible
                );
                assert_eq!(
                    next == IdempotencyKeyScan::Graphic,
                    state != IdempotencyKeyScan::Invalid
                        && visible
                        && (state == IdempotencyKeyScan::Graphic || byte != b' ')
                );
                if state == IdempotencyKeyScan::Invalid {
                    assert_eq!(next, IdempotencyKeyScan::Invalid);
                }
            }
        }
    }

    /// Exercises the production fold at each fail-closed boundary. Together with
    /// the exhaustive transition proof above, this establishes the accepted byte
    /// language for keys of any length without imposing a smaller proof-only bound.
    /// @exhaustive u8(256) = 256
    /// @obligation management_http.idempotency_key_admission_is_exact_and_fail_closed
    #[test]
    fn idempotency_key_admission_rejects_empty_overlong_and_every_invalid_byte() {
        for byte in u8::MIN..=u8::MAX {
            let singleton = idempotency_key_admission(&[byte]);
            assert_eq!(
                singleton == IdempotencyKeyAdmission::Accepted,
                (0x21..=0x7e).contains(&byte)
            );
            if !(0x20..=0x7e).contains(&byte) {
                assert_eq!(singleton, IdempotencyKeyAdmission::InvalidByte);
            }

            assert_eq!(
                idempotency_key_admission(&[]),
                IdempotencyKeyAdmission::EmptyOrBlank
            );
            assert_eq!(
                idempotency_key_admission(&[b'k'; MAX_IDEMPOTENCY_KEY_BYTES + 1]),
                IdempotencyKeyAdmission::TooLong
            );
        }
    }
}
