//! Budget-driven model-pool fallback selection over [`InferenceProfile`].
//!
//! Extends the existing ordered `primary + fallbacks` pool with deterministic
//! budget/token exhaustion selection while enforcing the cross-owner billing
//! fence: a user-owned candidate (BYOK/self-hosted/subscription) never silently
//! escalates into a paid platform candidate unless explicitly opted in.

use std::collections::BTreeSet;

use crate::{InferenceProfile, ProfileCandidate};

/// Billing-owner class used at the pool failover boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateCostOwner {
    Platform,
    UserOwned,
}

/// Deterministic outcome when selecting the next model in a pool after a
/// candidate exhausts its per-model token/call/cost limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BudgetFallbackDecision {
    /// Authorized next candidate in authored pool order.
    Selected(ProfileCandidate),
    /// The only remaining candidate(s) would escalate from a user-owned model
    /// into a paid platform model without explicit opt-in.
    BlockedPaidEscalation { candidate: ProfileCandidate },
    /// Every candidate in the pool has been exhausted.
    Exhausted,
}

/// Select the next eligible fallback candidate from `profile` in authored order.
pub fn select_budget_fallback<F>(
    profile: &InferenceProfile,
    exhausted_models: &BTreeSet<String>,
    source_owner: CandidateCostOwner,
    classify_owner: F,
    allow_paid_platform_fallback: bool,
) -> BudgetFallbackDecision
where
    F: Fn(&ProfileCandidate) -> CandidateCostOwner,
{
    let mut blocked_paid: Option<ProfileCandidate> = None;
    for candidate in profile.model_axis().candidates() {
        if exhausted_models.contains(&candidate.target.model_id) {
            continue;
        }
        let target_owner = classify_owner(&candidate);
        if source_owner == CandidateCostOwner::UserOwned
            && target_owner == CandidateCostOwner::Platform
            && !allow_paid_platform_fallback
        {
            if blocked_paid.is_none() {
                blocked_paid = Some(candidate);
            }
            continue;
        }
        return BudgetFallbackDecision::Selected(candidate);
    }
    match blocked_paid {
        Some(candidate) => BudgetFallbackDecision::BlockedPaidEscalation { candidate },
        None => BudgetFallbackDecision::Exhausted,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CredentialBinding, ModelTarget};

    fn cand(model: &str, provider: &str) -> ProfileCandidate {
        ProfileCandidate {
            target: ModelTarget {
                model_id: model.into(),
                provider_id: Some(provider.into()),
                protocol_endpoint_id: None,
                api_dialect: None,
                endpoint_name: None,
            },
            credential_binding: CredentialBinding::None,
        }
    }

    fn owner(c: &ProfileCandidate) -> CandidateCostOwner {
        if c.target.provider_id.as_deref() == Some("awaken-cloud") {
            CandidateCostOwner::Platform
        } else {
            CandidateCostOwner::UserOwned
        }
    }

    #[test]
    fn selects_next_user_owned_fallback_in_pool_order_when_primary_exhausted() {
        let profile = InferenceProfile {
            workspace_id: "ws-1".into(),
            primary: cand("claude-opus-4-8", "byok-anthropic"),
            fallbacks: vec![
                cand("deepseek-chat", "byok-deepseek"),
                cand("claude-sonnet-4-6", "awaken-cloud"),
            ],
            disabled_endpoint_ids: Vec::new(),
        };
        let exhausted = BTreeSet::from(["claude-opus-4-8".to_owned()]);
        let verdict = select_budget_fallback(
            &profile,
            &exhausted,
            CandidateCostOwner::UserOwned,
            owner,
            false,
        );
        assert_eq!(
            verdict,
            BudgetFallbackDecision::Selected(cand("deepseek-chat", "byok-deepseek"))
        );
    }

    #[test]
    fn blocks_silent_user_to_platform_escalation_unless_explicitly_opted_in() {
        let profile = InferenceProfile {
            workspace_id: "ws-1".into(),
            primary: cand("deepseek-chat", "byok-deepseek"),
            fallbacks: vec![cand("claude-sonnet-4-6", "awaken-cloud")],
            disabled_endpoint_ids: Vec::new(),
        };
        let exhausted = BTreeSet::from(["deepseek-chat".to_owned()]);

        assert_eq!(
            select_budget_fallback(
                &profile,
                &exhausted,
                CandidateCostOwner::UserOwned,
                owner,
                false,
            ),
            BudgetFallbackDecision::BlockedPaidEscalation {
                candidate: cand("claude-sonnet-4-6", "awaken-cloud"),
            }
        );

        assert_eq!(
            select_budget_fallback(
                &profile,
                &exhausted,
                CandidateCostOwner::UserOwned,
                owner,
                true,
            ),
            BudgetFallbackDecision::Selected(cand("claude-sonnet-4-6", "awaken-cloud"))
        );
    }

    #[test]
    fn returns_exhausted_when_all_pool_candidates_spent() {
        let profile = InferenceProfile {
            workspace_id: "ws-1".into(),
            primary: cand("claude-opus-4-8", "byok-anthropic"),
            fallbacks: vec![cand("deepseek-chat", "byok-deepseek")],
            disabled_endpoint_ids: Vec::new(),
        };
        let exhausted = BTreeSet::from(["claude-opus-4-8".to_owned(), "deepseek-chat".to_owned()]);
        assert_eq!(
            select_budget_fallback(
                &profile,
                &exhausted,
                CandidateCostOwner::UserOwned,
                owner,
                true,
            ),
            BudgetFallbackDecision::Exhausted
        );
    }
}
