//! Read-only Awaken extension for multi-dimensional Session usage and cost
//! attribution (`GET /v1/awaken/sessions/{id}/usage-attribution`).
//!
//! Projects directly from canonical `awaken_session_contract::SessionUsageAttribution`
//! without altering the Anthropic Managed Agents `/v1/sessions/{id}` wire shape.

use awaken_session_contract::{
    AttributedModelUsage, AttributedMoney, AttributionCurrency, CostBucket, CostOwner,
    PhysicalUsageTotals, PricingStatus, SessionModelUsage, SessionResourceAttribution,
    SessionUsageAttribution, UsageCoverage, UsageRole,
};
use axum::{Router, handler::Handler, routing::get};
use serde::{Deserialize, Serialize};

/// Exact minor-unit monetary wire shape with explicit currency code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributedMoneyDto {
    pub amount: String,
    pub currency: AttributionCurrency,
}

impl From<AttributedMoney> for AttributedMoneyDto {
    fn from(value: AttributedMoney) -> Self {
        Self {
            amount: value.amount_minor().to_string(),
            currency: value.currency(),
        }
    }
}

/// Token counts for one attributed model lane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributedTokensDto {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
}

impl From<SessionModelUsage> for AttributedTokensDto {
    fn from(value: SessionModelUsage) -> Self {
        Self {
            input_tokens: value.input_tokens,
            output_tokens: value.output_tokens,
            cache_read_input_tokens: value.cache_read_tokens,
            cache_creation_input_tokens: value.cache_creation_tokens,
        }
    }
}

/// One projected `(model, backend, role, owner, pricing_status)` line item.
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttributedModelUsageDto {
    pub model_id: String,
    pub backend_ref: String,
    pub role: UsageRole,
    pub cost_owner: CostOwner,
    pub pricing_status: PricingStatus,
    pub tokens: AttributedTokensDto,
    pub calls: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<AttributedMoneyDto>,
}

impl AttributedModelUsageDto {
    #[must_use]
    pub fn identity(&self) -> (&str, &str, UsageRole, CostOwner, PricingStatus) {
        (
            self.model_id.as_str(),
            self.backend_ref.as_str(),
            self.role,
            self.cost_owner,
            self.pricing_status,
        )
    }
}

impl PartialEq for AttributedModelUsageDto {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
            && self.tokens == other.tokens
            && self.calls == other.calls
            && self.cost == other.cost
    }
}

impl From<&AttributedModelUsage> for AttributedModelUsageDto {
    fn from(value: &AttributedModelUsage) -> Self {
        Self {
            model_id: value.model_id().to_owned(),
            backend_ref: value.backend_ref().to_owned(),
            role: value.role(),
            cost_owner: value.cost_owner(),
            pricing_status: value.pricing_status(),
            tokens: value.tokens().into(),
            calls: value.calls(),
            cost: value.cost().map(Into::into),
        }
    }
}

/// Non-token session resources (sandbox active seconds & server tools).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionResourceAttributionDto {
    pub cost_owner: CostOwner,
    pub pricing_status: PricingStatus,
    pub active_seconds: u64,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<AttributedMoneyDto>,
}

impl From<&SessionResourceAttribution> for SessionResourceAttributionDto {
    fn from(value: &SessionResourceAttribution) -> Self {
        Self {
            cost_owner: value.cost_owner(),
            pricing_status: value.pricing_status(),
            active_seconds: value.active_seconds(),
            web_search_requests: value.web_search_requests(),
            web_fetch_requests: value.web_fetch_requests(),
            cost: value.cost().map(Into::into),
        }
    }
}

/// Segregated cost bucket keyed by `(cost_owner, pricing_status, currency)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CostBucketDto {
    pub cost_owner: CostOwner,
    pub pricing_status: PricingStatus,
    pub currency: AttributionCurrency,
    pub amount: String,
}

impl From<&CostBucket> for CostBucketDto {
    fn from(value: &CostBucket) -> Self {
        Self {
            cost_owner: value.cost_owner(),
            pricing_status: value.pricing_status(),
            currency: value.currency(),
            amount: value.amount_minor().to_string(),
        }
    }
}

/// Physical totals across every model, role, and owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalUsageTotalsDto {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub calls: u64,
    pub active_seconds: u64,
    pub web_search_requests: u64,
    pub web_fetch_requests: u64,
}

impl From<PhysicalUsageTotals> for PhysicalUsageTotalsDto {
    fn from(value: PhysicalUsageTotals) -> Self {
        Self {
            input_tokens: value.input_tokens(),
            output_tokens: value.output_tokens(),
            cache_read_input_tokens: value.cache_read_tokens(),
            cache_creation_input_tokens: value.cache_creation_tokens(),
            calls: value.calls(),
            active_seconds: value.active_seconds(),
            web_search_requests: value.web_search_requests(),
            web_fetch_requests: value.web_fetch_requests(),
        }
    }
}

/// Pricing coverage breakdown separating priced, unpriced, and zero-marginal tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UsageCoverageDto {
    pub priced_tokens: u64,
    pub unpriced_tokens: u64,
    pub zero_marginal_tokens: u64,
}

impl From<UsageCoverage> for UsageCoverageDto {
    fn from(value: UsageCoverage) -> Self {
        Self {
            priced_tokens: value.priced_tokens(),
            unpriced_tokens: value.unpriced_tokens(),
            zero_marginal_tokens: value.zero_marginal_tokens(),
        }
    }
}

/// Read-only wire projection for `GET /v1/awaken/sessions/{id}/usage-attribution`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SessionUsageAttributionResponse {
    pub session_id: String,
    pub session_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing_snapshot_id: Option<String>,
    pub physical_totals: PhysicalUsageTotalsDto,
    pub by_model: Vec<AttributedModelUsageDto>,
    pub session_resources: SessionResourceAttributionDto,
    pub cost_buckets: Vec<CostBucketDto>,
    pub coverage: UsageCoverageDto,
}

impl From<SessionUsageAttribution> for SessionUsageAttributionResponse {
    fn from(value: SessionUsageAttribution) -> Self {
        Self {
            session_id: value.session_id().to_owned(),
            session_revision: value.session_revision(),
            pricing_snapshot_id: value.pricing_snapshot_id().map(ToOwned::to_owned),
            physical_totals: value.physical_totals().into(),
            by_model: value.by_model().iter().map(Into::into).collect(),
            session_resources: value.session_resources().into(),
            cost_buckets: value.cost_buckets().iter().map(Into::into).collect(),
            coverage: value.coverage().into(),
        }
    }
}

/// Mount the read-only usage-attribution projection under `/v1/awaken`.
pub fn session_usage_attribution_router<H, T, S>(handler: H) -> Router<S>
where
    H: Handler<T, S>,
    T: 'static,
    S: Clone + Send + Sync + 'static,
{
    Router::new().route("/v1/awaken/sessions/{id}/usage-attribution", get(handler))
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_session_contract::{
        ModelAttributionSpec, SessionUsage, project_session_usage_attribution,
    };

    #[test]
    fn wire_projection_round_trips_and_rejects_unknown_fields() {
        let attribution = project_session_usage_attribution(
            "ses_wire_1",
            3,
            &[ModelAttributionSpec::new(
                "gemini-4-neon",
                "acp:agy",
                UsageRole::Executor,
                CostOwner::Subscription,
                2,
                SessionModelUsage {
                    input_tokens: 15_000,
                    output_tokens: 3_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            )],
            &SessionUsage::default(),
            CostOwner::SelfHosted,
            None,
            None,
        )
        .unwrap();

        let dto = SessionUsageAttributionResponse::from(attribution);
        let json = serde_json::to_string(&dto).unwrap();
        let decoded: SessionUsageAttributionResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, dto);
        assert_eq!(decoded.coverage.unpriced_tokens, 18_000);
        assert!(decoded.by_model[0].cost.is_none());

        // deny_unknown_fields fails closed on stray keys.
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value
            .as_object_mut()
            .unwrap()
            .insert("unexpected".into(), serde_json::json!(true));
        assert!(serde_json::from_value::<SessionUsageAttributionResponse>(value).is_err());
    }
}
