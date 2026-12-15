// @formal entrypoint worker.acp_capability_is_detected_only_after_a_verified_handshake
// @formal entrypoint worker_credential.dynamic_observation_requires_exact_fact_and_half_open_lease
// @formal entrypoint worker_credential.expired_observation_never_executes
use awaken_acp_contract::{AcpCapabilityObservation, AcpCapabilityObservationState};
use awaken_agent_contract::credential::CredentialRef;
use awaken_credential_contract::CredentialObservationState;
use serde::{Deserialize, Serialize};

use crate::capability_agreement::{CapabilityEvidenceAgreement, merge_capability_evidence};
use crate::registry::{RegisteredWorker, WorkerSnapshot};

/// Closed lease rule for any dynamic Worker observation. Identity, state and
/// coherence are supplied as one exact-match axis by the typed observation;
/// time validity is a half-open interval so old evidence loses authority at
/// `valid_until_ms` and future evidence never becomes prematurely selectable.
#[must_use]
pub(crate) const fn dynamic_observation_admitted(
    exact_verified_fact: bool,
    observed_at_ms: u64,
    now_ms: u64,
    valid_until_ms: u64,
) -> bool {
    exact_verified_fact && observed_at_ms <= now_ms && now_ms < valid_until_ms
}

/// Final admission projection for asynchronous Worker observations.
///
/// Process readiness and static placement are intentionally computed without
/// waiting for Sandbox-backed probes. Missing dynamic evidence can only make a
/// ready Worker ineligible; it can never manufacture readiness or widen static
/// eligibility.
#[must_use]
pub const fn dynamic_evidence_admits(
    process_and_static_eligible: bool,
    credential_evidence_satisfied: bool,
    acp_evidence_satisfied: bool,
) -> bool {
    process_and_static_eligible && credential_evidence_satisfied && acp_evidence_satisfied
}

/// Point-in-time, non-secret credential evidence published by one Worker.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WorkerCredentialObservation {
    pub credential: CredentialRef,
    pub state: CredentialObservationState,
    pub observed_at_ms: u64,
    /// Exclusive deadline after which this observation is no longer placement
    /// evidence. A missing field from an older sender decodes to zero and
    /// therefore fails closed.
    #[serde(default)]
    pub valid_until_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

impl WorkerCredentialObservation {
    #[must_use]
    pub fn available(credential: CredentialRef, observed_at_ms: u64, valid_until_ms: u64) -> Self {
        Self {
            credential,
            state: CredentialObservationState::Available,
            observed_at_ms,
            valid_until_ms,
            reason_code: None,
        }
    }

    #[must_use]
    pub fn is_selectable_at(&self, credential: &CredentialRef, now_ms: u64) -> bool {
        dynamic_observation_admitted(
            self.state == CredentialObservationState::Available && &self.credential == credential,
            self.observed_at_ms,
            now_ms,
            self.valid_until_ms,
        )
    }
}

/// Worker-leased wrapper around one ACP capability observation. The inner
/// profile is protocol-neutral and secret-free; expiry is Worker authority.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerAcpCapabilityObservation {
    pub observation: AcpCapabilityObservation,
    #[serde(default)]
    pub valid_until_ms: u64,
}

impl WorkerAcpCapabilityObservation {
    #[must_use]
    pub fn is_selectable_at(
        &self,
        requirement: &WorkerAcpCapabilityRequirement,
        now_ms: u64,
    ) -> bool {
        let capability_matches = if let Some(parsed) =
            awaken_acp_contract::parse_capability_profile_token(&requirement.fingerprint)
        {
            format!("acp:{}", parsed.adapter_id) == requirement.backend_ref
                && self
                    .observation
                    .negotiated()
                    .is_some_and(|offered| parsed.is_satisfied_by(offered))
        } else {
            self.observation.fingerprint() == Some(requirement.fingerprint.as_str())
        };
        dynamic_observation_admitted(
            self.observation.state() == AcpCapabilityObservationState::Verified
                && self.observation.backend_ref() == requirement.backend_ref
                && capability_matches,
            self.observation.observed_at_ms(),
            now_ms,
            self.valid_until_ms,
        )
    }
}

/// Rolling-upgrade-safe ACP publication evidence across all live Ready Workers.
///
/// Decouples publication from homogeneous `adapter_version` strings (such as
/// `1.5.30` vs `1.5.31` or `container-image:v1` vs `v2`) by requiring exact
/// `protocol_version` agreement and taking the monotone intersection of
/// capabilities, modes, and config choices supported by every live Worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompatibleAcpCapabilityEvidence {
    pub adapter_version: String,
    pub observed_adapter_versions: Vec<String>,
    pub fingerprint: String,
    pub negotiated: awaken_acp_contract::NegotiatedAcpCapabilities,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompatibleAcpCapabilitySelection {
    Available(CompatibleAcpCapabilityEvidence),
    Unavailable,
    Incompatible,
}

fn is_canonical_acp_observation(cli_id: &str, evidence: &VerifiedAcpCapabilityEvidence) -> bool {
    awaken_acp_contract::parse_capability_profile_token(&evidence.fingerprint).is_some()
        || evidence.fingerprint
            == awaken_acp_contract::capability_fingerprint(
                cli_id,
                &evidence.adapter_version,
                &evidence.negotiated,
            )
}

fn intersect_negotiated_capabilities(
    candidates: &[VerifiedAcpCapabilityEvidence],
) -> Option<awaken_acp_contract::NegotiatedAcpCapabilities> {
    let first = candidates.first()?;
    let protocol_version = first.negotiated.protocol_version.clone();
    let mut load_session = first.negotiated.load_session;
    let mut prompt_image = first.negotiated.prompt_image;
    let mut prompt_audio = first.negotiated.prompt_audio;
    let mut prompt_embedded_context = first.negotiated.prompt_embedded_context;
    let mut mcp_http = first.negotiated.mcp_http;
    let mut mcp_sse = first.negotiated.mcp_sse;
    let mut session_list = first.negotiated.session_list;
    for candidate in &candidates[1..] {
        if candidate.negotiated.protocol_version != protocol_version {
            return None;
        }
        load_session &= candidate.negotiated.load_session;
        prompt_image &= candidate.negotiated.prompt_image;
        prompt_audio &= candidate.negotiated.prompt_audio;
        prompt_embedded_context &= candidate.negotiated.prompt_embedded_context;
        mcp_http &= candidate.negotiated.mcp_http;
        mcp_sse &= candidate.negotiated.mcp_sse;
        session_list &= candidate.negotiated.session_list;
    }
    // Deterministically intersect modes by native_id so selection is
    // order-independent across Worker list permutations.
    let mut modes: Vec<_> = first
        .negotiated
        .modes
        .iter()
        .filter(|mode| {
            candidates[1..].iter().all(|other| {
                other
                    .negotiated
                    .modes
                    .iter()
                    .any(|m| m.native_id == mode.native_id)
            })
        })
        .cloned()
        .collect();
    modes.sort_by(|a, b| a.native_id.cmp(&b.native_id));
    modes.dedup_by(|a, b| a.native_id == b.native_id);

    // Deterministically intersect config options and their choices.
    let mut config_options: Vec<_> = first
        .negotiated
        .config_options
        .iter()
        .filter_map(|option| {
            let matching_others: Vec<_> = candidates[1..]
                .iter()
                .map(|other| {
                    other
                        .negotiated
                        .config_options
                        .iter()
                        .find(|o| o.native_id == option.native_id)
                })
                .collect::<Option<Vec<_>>>()?;
            let mut choices: Vec<_> = option
                .choices
                .iter()
                .filter(|choice| {
                    matching_others.iter().all(|other| {
                        other
                            .choices
                            .iter()
                            .any(|c| c.native_value == choice.native_value)
                    })
                })
                .cloned()
                .collect();
            choices.sort_by(|a, b| a.native_value.cmp(&b.native_value));
            choices.dedup_by(|a, b| a.native_value == b.native_value);
            let mut intersected = option.clone();
            intersected.choices = choices;
            Some(intersected)
        })
        .collect();
    config_options.sort_by(|a, b| a.native_id.cmp(&b.native_id));
    config_options.dedup_by(|a, b| a.native_id == b.native_id);

    Some(awaken_acp_contract::NegotiatedAcpCapabilities {
        protocol_version,
        load_session,
        prompt_image,
        prompt_audio,
        prompt_embedded_context,
        mcp_http,
        mcp_sse,
        session_list,
        modes,
        config_options,
    })
}

/// Select a version-decoupled, rolling-upgrade-safe ACP capability profile
/// across the current Worker fleet.
///
/// - When every live observation carries a canonical ACP fingerprint (produced
///   by `capability_fingerprint` or `capability_profile_token`), Workers on
///   different patch versions (`1.5.30` vs `1.5.31`) or container images
///   (`container-image:v1` vs `v2`) remain compatible as long as they share the
///   exact `protocol_version`. The returned fingerprint is the canonical
///   version-free `acp-cap-v1:...` token for the intersected capabilities.
/// - Conflicting `protocol_version` values fail closed as `Incompatible`
///   through the same order-independent agreement kernel.
/// - Non-canonical custom fingerprints (e.g. legacy synthetic test fixtures)
///   fall back to strict exact agreement and preserve their verbatim fingerprint.
#[must_use]
pub fn select_compatible_acp_capability<'a>(
    workers: impl IntoIterator<Item = &'a RegisteredWorker>,
    backend_ref: &str,
    credential: Option<&CredentialRef>,
    now_ms: u64,
) -> CompatibleAcpCapabilitySelection {
    let evidence = workers
        .into_iter()
        .map(|registered| &registered.snapshot)
        .filter(|worker| worker_accepts_dynamic_evidence(worker, credential, now_ms))
        .flat_map(|worker| worker.acp_capability_observations.iter())
        .filter(|capability| {
            capability.valid_until_ms > now_ms
                && capability.observation.observed_at_ms() <= now_ms
                && capability.observation.backend_ref() == backend_ref
        })
        .filter_map(|capability| {
            capability.observation.clone().into_verified_evidence().map(
                |(adapter_version, fingerprint, negotiated)| VerifiedAcpCapabilityEvidence {
                    adapter_version,
                    fingerprint,
                    negotiated,
                },
            )
        })
        .collect::<Vec<_>>();
    if evidence.is_empty() {
        return CompatibleAcpCapabilitySelection::Unavailable;
    }

    let cli_id = backend_ref.strip_prefix("acp:");
    let all_canonical = cli_id.is_some_and(|id| {
        evidence
            .iter()
            .all(|candidate| is_canonical_acp_observation(id, candidate))
    });

    if !all_canonical {
        let mut selected: Option<&VerifiedAcpCapabilityEvidence> = None;
        let mut agreement = CapabilityEvidenceAgreement::Empty;
        for candidate in &evidence {
            let matches_selected = selected == Some(candidate);
            agreement = merge_capability_evidence(agreement, matches_selected);
            if selected.is_none() {
                selected = Some(candidate);
            }
        }
        return match (agreement, selected) {
            (CapabilityEvidenceAgreement::One, Some(only)) => {
                CompatibleAcpCapabilitySelection::Available(CompatibleAcpCapabilityEvidence {
                    adapter_version: only.adapter_version.clone(),
                    observed_adapter_versions: vec![only.adapter_version.clone()],
                    fingerprint: only.fingerprint.clone(),
                    negotiated: only.negotiated.clone(),
                })
            }
            (CapabilityEvidenceAgreement::Conflict, _) => {
                CompatibleAcpCapabilitySelection::Incompatible
            }
            _ => CompatibleAcpCapabilitySelection::Unavailable,
        };
    }

    let cli_id = cli_id.expect("all_canonical implies acp:<cli> backend_ref");
    let mut selected_proto: Option<&str> = None;
    let mut agreement = CapabilityEvidenceAgreement::Empty;
    for candidate in &evidence {
        let proto = candidate.negotiated.protocol_version.as_str();
        let matches_selected = selected_proto == Some(proto);
        agreement = merge_capability_evidence(agreement, matches_selected);
        if selected_proto.is_none() {
            selected_proto = Some(proto);
        }
    }
    if agreement != CapabilityEvidenceAgreement::One {
        return CompatibleAcpCapabilitySelection::Incompatible;
    }
    let Some(negotiated) = intersect_negotiated_capabilities(&evidence) else {
        return CompatibleAcpCapabilitySelection::Incompatible;
    };
    let mut versions: std::collections::BTreeSet<String> = evidence
        .iter()
        .map(|candidate| candidate.adapter_version.clone())
        .collect();
    let observed_adapter_versions: Vec<String> = versions.iter().cloned().collect();
    let adapter_version = versions
        .pop_last()
        .expect("non-empty evidence has at least one adapter version");
    let fingerprint = awaken_acp_contract::capability_profile_token(cli_id, &negotiated);
    CompatibleAcpCapabilitySelection::Available(CompatibleAcpCapabilityEvidence {
        adapter_version,
        observed_adapter_versions,
        fingerprint,
        negotiated,
    })
}

/// One coherent ACP handshake that may be pinned into a publication or shown
/// by a management read model. Selection remains in the Worker domain because
/// only this domain owns the liveness, incarnation, credential, and observation
/// fences that make the evidence usable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAcpCapabilityEvidence {
    pub adapter_version: String,
    pub fingerprint: String,
    pub negotiated: awaken_acp_contract::NegotiatedAcpCapabilities,
}

/// Exhaustive outcome of selecting live ACP evidence across every Worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VerifiedAcpCapabilitySelection {
    Available(VerifiedAcpCapabilityEvidence),
    Unavailable,
    Incompatible,
}

/// Select the one coherent live ACP profile across the current Worker view.
/// A credential requirement, when present, must be satisfied by the same
/// Worker snapshot as the capability observation.
#[must_use]
pub fn select_verified_acp_capability<'a>(
    workers: impl IntoIterator<Item = &'a RegisteredWorker>,
    backend_ref: &str,
    credential: Option<&CredentialRef>,
    now_ms: u64,
) -> VerifiedAcpCapabilitySelection {
    let evidence = workers
        .into_iter()
        .map(|registered| &registered.snapshot)
        .filter(|worker| worker_accepts_dynamic_evidence(worker, credential, now_ms))
        .flat_map(|worker| worker.acp_capability_observations.iter())
        .filter(|capability| {
            capability.valid_until_ms > now_ms
                && capability.observation.observed_at_ms() <= now_ms
                && capability.observation.backend_ref() == backend_ref
        })
        .filter_map(|capability| {
            capability.observation.clone().into_verified_evidence().map(
                |(adapter_version, fingerprint, negotiated)| VerifiedAcpCapabilityEvidence {
                    adapter_version,
                    fingerprint,
                    negotiated,
                },
            )
        })
        .collect::<Vec<_>>();
    let mut selected = None;
    let mut agreement = CapabilityEvidenceAgreement::Empty;
    for candidate in evidence {
        let matches_selected = selected.as_ref() == Some(&candidate);
        agreement = merge_capability_evidence(agreement, matches_selected);
        if selected.is_none() {
            selected = Some(candidate);
        }
    }
    match (agreement, selected) {
        (CapabilityEvidenceAgreement::Empty, None) => VerifiedAcpCapabilitySelection::Unavailable,
        (CapabilityEvidenceAgreement::One, Some(only)) => {
            VerifiedAcpCapabilitySelection::Available(only)
        }
        (CapabilityEvidenceAgreement::Conflict, _) => VerifiedAcpCapabilitySelection::Incompatible,
        _ => unreachable!("evidence agreement and selected profile are coherent"),
    }
}

fn worker_accepts_dynamic_evidence(
    worker: &WorkerSnapshot,
    credential: Option<&CredentialRef>,
    now_ms: u64,
) -> bool {
    matches!(worker.standing(now_ms), crate::WorkerStanding::Ready)
        && credential.is_none_or(|credential| {
            worker
                .credential_observations
                .iter()
                .any(|observation| observation.is_selectable_at(credential, now_ms))
        })
}

/// Exact dynamic ACP profile required by an immutable publication.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct WorkerAcpCapabilityRequirement {
    pub backend_ref: String,
    pub fingerprint: String,
}
