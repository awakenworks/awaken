// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Pure read-only usage attribution projection and multi-dimensional budget policy evaluation over Session usage facts.
//! Multi-dimensional usage attribution, cost-owner bucketing, and per-model
//! token/cost budget evaluation owned by the Session contract.
//!
//! Pure domain logic (zero I/O, integer minor-unit arithmetic only). Projects
//! directly from canonical [`SessionUsage`] facts without creating a parallel
//! billing authority or polluting the Anthropic Managed Agents wire schema.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::budget::{
    ManagedBudgetUsageCursor, ManagedListPriceError, ManagedListPriceSnapshot,
    ManagedTokenListRates, SessionBudgetState, SessionModelUsage, SessionUsage,
};

/// Who pays for or hosts a model/resource invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostOwner {
    /// Cloud platform managed model or sandbox environment billed by Awaken Cloud.
    Platform,
    /// Customer-supplied external API key (Bring Your Own Key).
    Byok,
    /// Locally hosted open-source inference (e.g. Ollama / vLLM) with zero
    /// marginal API fee.
    SelfHosted,
    /// Subscription-backed CLI/channel (e.g. Claude Code / Codex / AGY) with
    /// quota windows rather than per-token pricing.
    Subscription,
}

impl CostOwner {
    #[must_use]
    pub const fn is_platform(self) -> bool {
        matches!(self, Self::Platform)
    }

    #[must_use]
    pub const fn is_user_owned(self) -> bool {
        !self.is_platform()
    }
}

/// Pricing truthfulness classification — never conflates `Unpriced` with zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PricingStatus {
    /// Authoritative platform list price from a frozen platform snapshot.
    Authoritative,
    /// Reference/estimated price (e.g. BYOK public list price or user price card).
    Estimated,
    /// Verified zero marginal API fee (e.g. self-hosted local inference).
    ZeroMarginal,
    /// No unit price available (e.g. subscription quota or unpriced BYOK model).
    Unpriced,
}

/// Supported billing/reference currencies in minor integer units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum AttributionCurrency {
    /// US Dollar minor units (cents, 100 = $1.00).
    USD,
    /// Chinese Yuan minor units (fen, 100 = ¥1.00).
    CNY,
}

/// Execution role of an LLM invocation so auxiliary/decision spend is never dark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UsageRole {
    Executor,
    Advisor,
    Judge,
    OutputRepair,
    Compactor,
    Memory,
    Dream,
    Auxiliary,
}

/// Exact integer monetary value in the currency's minor unit (cents / fen).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AttributedMoney {
    amount_minor: u64,
    currency: AttributionCurrency,
}

impl AttributedMoney {
    #[must_use]
    pub const fn new(amount_minor: u64, currency: AttributionCurrency) -> Self {
        Self {
            amount_minor,
            currency,
        }
    }

    #[must_use]
    pub const fn amount_minor(self) -> u64 {
        self.amount_minor
    }

    #[must_use]
    pub const fn currency(self) -> AttributionCurrency {
        self.currency
    }
}

/// Reference token rates in micro-units of `currency` per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferenceModelRates {
    currency: AttributionCurrency,
    input_micros_per_million: u64,
    output_micros_per_million: u64,
    cache_read_micros_per_million: u64,
    cache_creation_micros_per_million: u64,
}

impl ReferenceModelRates {
    #[must_use]
    pub const fn new(
        currency: AttributionCurrency,
        input_micros_per_million: u64,
        output_micros_per_million: u64,
        cache_read_micros_per_million: u64,
        cache_creation_micros_per_million: u64,
    ) -> Self {
        Self {
            currency,
            input_micros_per_million,
            output_micros_per_million,
            cache_read_micros_per_million,
            cache_creation_micros_per_million,
        }
    }

    #[must_use]
    pub fn from_managed_usd(rates: ManagedTokenListRates) -> Self {
        Self {
            currency: AttributionCurrency::USD,
            input_micros_per_million: rates.input_micros_per_million,
            output_micros_per_million: rates.output_micros_per_million,
            cache_read_micros_per_million: rates.cache_read_micros_per_million,
            cache_creation_micros_per_million: rates.cache_creation_micros_per_million,
        }
    }

    #[must_use]
    pub const fn currency(self) -> AttributionCurrency {
        self.currency
    }

    pub fn compute_minor(self, usage: SessionModelUsage) -> Result<u64, ManagedListPriceError> {
        let mut numerator = 0_u128;
        for (tokens, rate) in [
            (usage.input_tokens, self.input_micros_per_million),
            (usage.output_tokens, self.output_micros_per_million),
            (usage.cache_read_tokens, self.cache_read_micros_per_million),
            (
                usage.cache_creation_tokens,
                self.cache_creation_micros_per_million,
            ),
        ] {
            let term = u128::from(tokens)
                .checked_mul(u128::from(rate))
                .ok_or_else(|| ManagedListPriceError::InvalidSnapshot("cost overflow".into()))?;
            numerator = numerator
                .checked_add(term)
                .ok_or_else(|| ManagedListPriceError::InvalidSnapshot("cost overflow".into()))?;
        }
        let denominator =
            SessionBudgetState::MICROS_PER_MINOR_USD * SessionBudgetState::COST_DENOMINATOR;
        let whole = numerator / denominator;
        let remainder = numerator % denominator;
        let rounded = whole
            .checked_add(u128::from(remainder >= denominator.div_ceil(2)))
            .ok_or_else(|| ManagedListPriceError::InvalidSnapshot("cost overflow".into()))?;
        u64::try_from(rounded)
            .map_err(|_| ManagedListPriceError::InvalidSnapshot("cost overflow".into()))
    }
}

/// Optional user/workspace reference price card for BYOK or multi-currency models.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReferencePriceCard {
    card_id: Option<String>,
    model_rates: BTreeMap<String, ReferenceModelRates>,
}

impl ReferencePriceCard {
    #[must_use]
    pub fn new(
        card_id: Option<String>,
        model_rates: BTreeMap<String, ReferenceModelRates>,
    ) -> Self {
        Self {
            card_id,
            model_rates,
        }
    }

    #[must_use]
    pub fn card_id(&self) -> Option<&str> {
        self.card_id.as_deref()
    }

    #[must_use]
    pub fn rate_for(&self, model_id: &str) -> Option<&ReferenceModelRates> {
        self.model_rates.get(model_id)
    }
}

/// Provenance metadata frozen at invocation/session admission for one model lane.
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
pub struct ModelAttributionSpec {
    model_id: String,
    backend_ref: String,
    role: UsageRole,
    cost_owner: CostOwner,
    calls: u64,
    tokens: SessionModelUsage,
}

impl ModelAttributionSpec {
    #[must_use]
    pub fn new(
        model_id: impl Into<String>,
        backend_ref: impl Into<String>,
        role: UsageRole,
        cost_owner: CostOwner,
        calls: u64,
        tokens: SessionModelUsage,
    ) -> Self {
        Self {
            model_id: model_id.into(),
            backend_ref: backend_ref.into(),
            role,
            cost_owner,
            calls,
            tokens,
        }
    }

    #[must_use]
    pub fn identity(&self) -> (&str, &str, UsageRole, CostOwner) {
        (
            self.model_id.as_str(),
            self.backend_ref.as_str(),
            self.role,
            self.cost_owner,
        )
    }

    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    #[must_use]
    pub fn backend_ref(&self) -> &str {
        &self.backend_ref
    }

    #[must_use]
    pub const fn role(&self) -> UsageRole {
        self.role
    }

    #[must_use]
    pub const fn cost_owner(&self) -> CostOwner {
        self.cost_owner
    }

    #[must_use]
    pub const fn calls(&self) -> u64 {
        self.calls
    }

    #[must_use]
    pub const fn tokens(&self) -> SessionModelUsage {
        self.tokens
    }
}

impl PartialEq for ModelAttributionSpec {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
            && self.calls == other.calls
            && self.tokens == other.tokens
    }
}

/// One projected per-(model, backend, role, owner) usage line item.
#[derive(Debug, Clone, Eq, Serialize, Deserialize)]
pub struct AttributedModelUsage {
    model_id: String,
    backend_ref: String,
    role: UsageRole,
    cost_owner: CostOwner,
    pricing_status: PricingStatus,
    tokens: SessionModelUsage,
    calls: u64,
    cost: Option<AttributedMoney>,
}

impl AttributedModelUsage {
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

    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    #[must_use]
    pub fn backend_ref(&self) -> &str {
        &self.backend_ref
    }

    #[must_use]
    pub const fn role(&self) -> UsageRole {
        self.role
    }

    #[must_use]
    pub const fn cost_owner(&self) -> CostOwner {
        self.cost_owner
    }

    #[must_use]
    pub const fn pricing_status(&self) -> PricingStatus {
        self.pricing_status
    }

    #[must_use]
    pub const fn tokens(&self) -> SessionModelUsage {
        self.tokens
    }

    #[must_use]
    pub const fn calls(&self) -> u64 {
        self.calls
    }

    #[must_use]
    pub const fn cost(&self) -> Option<AttributedMoney> {
        self.cost
    }
}

impl PartialEq for AttributedModelUsage {
    fn eq(&self, other: &Self) -> bool {
        self.identity() == other.identity()
            && self.tokens == other.tokens
            && self.calls == other.calls
            && self.cost == other.cost
    }
}

/// Non-token session resources (active sandbox seconds and server tools).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionResourceAttribution {
    cost_owner: CostOwner,
    pricing_status: PricingStatus,
    active_seconds: u64,
    web_search_requests: u64,
    web_fetch_requests: u64,
    cost: Option<AttributedMoney>,
}

impl SessionResourceAttribution {
    #[must_use]
    pub const fn cost_owner(&self) -> CostOwner {
        self.cost_owner
    }

    #[must_use]
    pub const fn pricing_status(&self) -> PricingStatus {
        self.pricing_status
    }

    #[must_use]
    pub const fn active_seconds(&self) -> u64 {
        self.active_seconds
    }

    #[must_use]
    pub const fn web_search_requests(&self) -> u64 {
        self.web_search_requests
    }

    #[must_use]
    pub const fn web_fetch_requests(&self) -> u64 {
        self.web_fetch_requests
    }

    #[must_use]
    pub const fn cost(&self) -> Option<AttributedMoney> {
        self.cost
    }
}

/// Strictly segregated cost bucket keyed by `(cost_owner, pricing_status, currency)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CostBucket {
    cost_owner: CostOwner,
    pricing_status: PricingStatus,
    currency: AttributionCurrency,
    amount_minor: u64,
}

impl CostBucket {
    #[must_use]
    pub const fn cost_owner(self) -> CostOwner {
        self.cost_owner
    }

    #[must_use]
    pub const fn pricing_status(self) -> PricingStatus {
        self.pricing_status
    }

    #[must_use]
    pub const fn currency(self) -> AttributionCurrency {
        self.currency
    }

    #[must_use]
    pub const fn amount_minor(self) -> u64 {
        self.amount_minor
    }
}

/// Pricing coverage summary distinguishing priced, unpriced, and zero-marginal tokens.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageCoverage {
    priced_tokens: u64,
    unpriced_tokens: u64,
    zero_marginal_tokens: u64,
}

impl UsageCoverage {
    #[must_use]
    pub const fn priced_tokens(self) -> u64 {
        self.priced_tokens
    }

    #[must_use]
    pub const fn unpriced_tokens(self) -> u64 {
        self.unpriced_tokens
    }

    #[must_use]
    pub const fn zero_marginal_tokens(self) -> u64 {
        self.zero_marginal_tokens
    }
}

/// Physical totals that always sum additively across every model and owner.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhysicalUsageTotals {
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_creation_tokens: u64,
    calls: u64,
    active_seconds: u64,
    web_search_requests: u64,
    web_fetch_requests: u64,
}

impl PhysicalUsageTotals {
    #[must_use]
    pub const fn input_tokens(self) -> u64 {
        self.input_tokens
    }

    #[must_use]
    pub const fn output_tokens(self) -> u64 {
        self.output_tokens
    }

    #[must_use]
    pub const fn cache_read_tokens(self) -> u64 {
        self.cache_read_tokens
    }

    #[must_use]
    pub const fn cache_creation_tokens(self) -> u64 {
        self.cache_creation_tokens
    }

    #[must_use]
    pub const fn calls(self) -> u64 {
        self.calls
    }

    #[must_use]
    pub const fn active_seconds(self) -> u64 {
        self.active_seconds
    }

    #[must_use]
    pub const fn web_search_requests(self) -> u64 {
        self.web_search_requests
    }

    #[must_use]
    pub const fn web_fetch_requests(self) -> u64 {
        self.web_fetch_requests
    }

    #[must_use]
    pub const fn total_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_creation_tokens)
    }

    #[must_use]
    pub const fn non_cached_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_creation_tokens)
    }

    fn accumulate(&mut self, other: Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_tokens = self
            .cache_read_tokens
            .saturating_add(other.cache_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(other.cache_creation_tokens);
        self.calls = self.calls.saturating_add(other.calls);
        self.active_seconds = self.active_seconds.saturating_add(other.active_seconds);
        self.web_search_requests = self
            .web_search_requests
            .saturating_add(other.web_search_requests);
        self.web_fetch_requests = self
            .web_fetch_requests
            .saturating_add(other.web_fetch_requests);
    }
}

/// Complete read-only usage & cost attribution projection for one Session or rollup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUsageAttribution {
    session_id: String,
    session_revision: u64,
    pricing_snapshot_id: Option<String>,
    physical_totals: PhysicalUsageTotals,
    by_model: Vec<AttributedModelUsage>,
    session_resources: SessionResourceAttribution,
    cost_buckets: Vec<CostBucket>,
    coverage: UsageCoverage,
}

impl SessionUsageAttribution {
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    #[must_use]
    pub const fn session_revision(&self) -> u64 {
        self.session_revision
    }

    #[must_use]
    pub fn pricing_snapshot_id(&self) -> Option<&str> {
        self.pricing_snapshot_id.as_deref()
    }

    #[must_use]
    pub const fn physical_totals(&self) -> PhysicalUsageTotals {
        self.physical_totals
    }

    #[must_use]
    pub fn by_model(&self) -> &[AttributedModelUsage] {
        &self.by_model
    }

    #[must_use]
    pub const fn session_resources(&self) -> &SessionResourceAttribution {
        &self.session_resources
    }

    #[must_use]
    pub fn cost_buckets(&self) -> &[CostBucket] {
        &self.cost_buckets
    }

    #[must_use]
    pub const fn coverage(&self) -> UsageCoverage {
        self.coverage
    }
}

#[must_use]
pub const fn model_total_tokens(usage: SessionModelUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_read_tokens)
        .saturating_add(usage.cache_creation_tokens)
}

#[must_use]
pub const fn model_non_cached_tokens(usage: SessionModelUsage) -> u64 {
    usage
        .input_tokens
        .saturating_add(usage.output_tokens)
        .saturating_add(usage.cache_creation_tokens)
}

/// Project committed per-model usage specs and session resource usage into a segregated
/// [`SessionUsageAttribution`] using optional platform and user price cards.
pub fn project_session_usage_attribution(
    session_id: impl Into<String>,
    session_revision: u64,
    model_specs: &[ModelAttributionSpec],
    session_usage: &SessionUsage,
    resource_owner: CostOwner,
    platform_snapshot: Option<&ManagedListPriceSnapshot>,
    reference_card: Option<&ReferencePriceCard>,
) -> Result<SessionUsageAttribution, ManagedListPriceError> {
    let mut totals = PhysicalUsageTotals {
        active_seconds: session_usage.active_seconds,
        web_search_requests: session_usage.web_search_requests,
        web_fetch_requests: session_usage.web_fetch_requests,
        ..PhysicalUsageTotals::default()
    };
    let mut buckets: BTreeMap<(CostOwner, PricingStatus, AttributionCurrency), u64> =
        BTreeMap::new();
    let mut coverage = UsageCoverage::default();
    let mut by_model = Vec::with_capacity(model_specs.len());

    for spec in model_specs {
        totals.input_tokens = totals.input_tokens.saturating_add(spec.tokens.input_tokens);
        totals.output_tokens = totals
            .output_tokens
            .saturating_add(spec.tokens.output_tokens);
        totals.cache_read_tokens = totals
            .cache_read_tokens
            .saturating_add(spec.tokens.cache_read_tokens);
        totals.cache_creation_tokens = totals
            .cache_creation_tokens
            .saturating_add(spec.tokens.cache_creation_tokens);
        totals.calls = totals.calls.saturating_add(spec.calls);

        let token_sum = model_total_tokens(spec.tokens);
        let (pricing_status, cost) =
            price_model_invocation(spec, platform_snapshot, reference_card)?;

        match pricing_status {
            PricingStatus::Authoritative | PricingStatus::Estimated => {
                coverage.priced_tokens = coverage.priced_tokens.saturating_add(token_sum);
                if let Some(money) = cost {
                    let entry = buckets
                        .entry((spec.cost_owner, pricing_status, money.currency))
                        .or_insert(0);
                    *entry = entry.saturating_add(money.amount_minor);
                }
            }
            PricingStatus::ZeroMarginal => {
                coverage.zero_marginal_tokens =
                    coverage.zero_marginal_tokens.saturating_add(token_sum);
            }
            PricingStatus::Unpriced => {
                coverage.unpriced_tokens = coverage.unpriced_tokens.saturating_add(token_sum);
            }
        }

        by_model.push(AttributedModelUsage {
            model_id: spec.model_id.clone(),
            backend_ref: spec.backend_ref.clone(),
            role: spec.role,
            cost_owner: spec.cost_owner,
            pricing_status,
            tokens: spec.tokens,
            calls: spec.calls,
            cost,
        });
    }

    let (resource_status, resource_cost) =
        price_session_resources(session_usage, resource_owner, platform_snapshot)?;
    if let Some(money) = resource_cost {
        let entry = buckets
            .entry((resource_owner, resource_status, money.currency))
            .or_insert(0);
        *entry = entry.saturating_add(money.amount_minor);
    }

    let cost_buckets = collect_cost_buckets(buckets);

    Ok(SessionUsageAttribution {
        session_id: session_id.into(),
        session_revision,
        pricing_snapshot_id: platform_snapshot.map(|snap| snap.snapshot_id.clone()),
        physical_totals: totals,
        by_model,
        session_resources: SessionResourceAttribution {
            cost_owner: resource_owner,
            pricing_status: resource_status,
            active_seconds: session_usage.active_seconds,
            web_search_requests: session_usage.web_search_requests,
            web_fetch_requests: session_usage.web_fetch_requests,
            cost: resource_cost,
        },
        cost_buckets,
        coverage,
    })
}

fn collect_cost_buckets(
    buckets: BTreeMap<(CostOwner, PricingStatus, AttributionCurrency), u64>,
) -> Vec<CostBucket> {
    buckets
        .into_iter()
        .map(
            |((cost_owner, pricing_status, currency), amount_minor)| CostBucket {
                cost_owner,
                pricing_status,
                currency,
                amount_minor,
            },
        )
        .collect()
}

fn price_model_invocation(
    spec: &ModelAttributionSpec,
    platform_snapshot: Option<&ManagedListPriceSnapshot>,
    reference_card: Option<&ReferencePriceCard>,
) -> Result<(PricingStatus, Option<AttributedMoney>), ManagedListPriceError> {
    match spec.cost_owner {
        CostOwner::SelfHosted => Ok((PricingStatus::ZeroMarginal, None)),
        CostOwner::Subscription => Ok((PricingStatus::Unpriced, None)),
        CostOwner::Platform => {
            if let Some(rates) = platform_snapshot.and_then(|s| s.model_rates.get(&spec.model_id)) {
                let minor =
                    ReferenceModelRates::from_managed_usd(*rates).compute_minor(spec.tokens)?;
                Ok((
                    PricingStatus::Authoritative,
                    Some(AttributedMoney::new(minor, AttributionCurrency::USD)),
                ))
            } else {
                Ok((PricingStatus::Unpriced, None))
            }
        }
        CostOwner::Byok => {
            if let Some(rates) = reference_card.and_then(|c| c.rate_for(&spec.model_id)) {
                let minor = rates.compute_minor(spec.tokens)?;
                Ok((
                    PricingStatus::Estimated,
                    Some(AttributedMoney::new(minor, rates.currency)),
                ))
            } else if let Some(rates) =
                platform_snapshot.and_then(|s| s.model_rates.get(&spec.model_id))
            {
                let minor =
                    ReferenceModelRates::from_managed_usd(*rates).compute_minor(spec.tokens)?;
                Ok((
                    PricingStatus::Estimated,
                    Some(AttributedMoney::new(minor, AttributionCurrency::USD)),
                ))
            } else {
                Ok((PricingStatus::Unpriced, None))
            }
        }
    }
}

fn price_session_resources(
    session_usage: &SessionUsage,
    resource_owner: CostOwner,
    platform_snapshot: Option<&ManagedListPriceSnapshot>,
) -> Result<(PricingStatus, Option<AttributedMoney>), ManagedListPriceError> {
    if resource_owner == CostOwner::SelfHosted {
        return Ok((PricingStatus::ZeroMarginal, None));
    }
    let Some(snapshot) = platform_snapshot else {
        return Ok((PricingStatus::Unpriced, None));
    };
    if resource_owner != CostOwner::Platform {
        return Ok((PricingStatus::Unpriced, None));
    }
    let resource_only = ManagedBudgetUsageCursor {
        by_model: BTreeMap::new(),
        active_seconds: session_usage.active_seconds,
        web_search_requests: session_usage.web_search_requests,
        web_fetch_requests: session_usage.web_fetch_requests,
    };
    let minor = snapshot.public_usage_list_cost_minor(resource_only)?;
    Ok((
        PricingStatus::Authoritative,
        Some(AttributedMoney::new(minor, AttributionCurrency::USD)),
    ))
}

type ModelRollupKey = (String, String, UsageRole, CostOwner, PricingStatus);

fn merge_model_entry(
    model_map: &mut BTreeMap<ModelRollupKey, AttributedModelUsage>,
    item: &AttributedModelUsage,
) {
    let key = (
        item.model_id.clone(),
        item.backend_ref.clone(),
        item.role,
        item.cost_owner,
        item.pricing_status,
    );
    let entry = model_map
        .entry(key)
        .or_insert_with(|| AttributedModelUsage {
            model_id: item.model_id.clone(),
            backend_ref: item.backend_ref.clone(),
            role: item.role,
            cost_owner: item.cost_owner,
            pricing_status: item.pricing_status,
            tokens: SessionModelUsage::default(),
            calls: 0,
            cost: None,
        });
    entry.tokens.input_tokens = entry
        .tokens
        .input_tokens
        .saturating_add(item.tokens.input_tokens);
    entry.tokens.output_tokens = entry
        .tokens
        .output_tokens
        .saturating_add(item.tokens.output_tokens);
    entry.tokens.cache_read_tokens = entry
        .tokens
        .cache_read_tokens
        .saturating_add(item.tokens.cache_read_tokens);
    entry.tokens.cache_creation_tokens = entry
        .tokens
        .cache_creation_tokens
        .saturating_add(item.tokens.cache_creation_tokens);
    entry.calls = entry.calls.saturating_add(item.calls);
    if let Some(money) = item.cost {
        entry.cost = Some(match entry.cost {
            Some(prev) if prev.currency == money.currency => AttributedMoney::new(
                prev.amount_minor.saturating_add(money.amount_minor),
                prev.currency,
            ),
            _ => money,
        });
    }
}

/// Associative, commutative rollup over multiple Session attributions (e.g.
/// multi-agent Workflow stages + Dream runs). Never mixes cost buckets across
/// owners, pricing statuses, or currencies.
#[must_use]
pub fn merge_usage_attributions(
    rollup_id: impl Into<String>,
    items: &[SessionUsageAttribution],
) -> SessionUsageAttribution {
    let mut totals = PhysicalUsageTotals::default();
    let mut buckets: BTreeMap<(CostOwner, PricingStatus, AttributionCurrency), u64> =
        BTreeMap::new();
    let mut coverage = UsageCoverage::default();
    let mut model_map: BTreeMap<ModelRollupKey, AttributedModelUsage> = BTreeMap::new();
    let (mut res_active, mut res_search, mut res_fetch, mut res_platform_usd) =
        (0_u64, 0_u64, 0_u64, 0_u64);
    let mut has_platform_res = false;

    for item in items {
        totals.accumulate(item.physical_totals);
        coverage.priced_tokens = coverage
            .priced_tokens
            .saturating_add(item.coverage.priced_tokens);
        coverage.unpriced_tokens = coverage
            .unpriced_tokens
            .saturating_add(item.coverage.unpriced_tokens);
        coverage.zero_marginal_tokens = coverage
            .zero_marginal_tokens
            .saturating_add(item.coverage.zero_marginal_tokens);
        for bucket in &item.cost_buckets {
            let entry = buckets
                .entry((bucket.cost_owner, bucket.pricing_status, bucket.currency))
                .or_insert(0);
            *entry = entry.saturating_add(bucket.amount_minor);
        }
        for model in &item.by_model {
            merge_model_entry(&mut model_map, model);
        }
        res_active = res_active.saturating_add(item.session_resources.active_seconds);
        res_search = res_search.saturating_add(item.session_resources.web_search_requests);
        res_fetch = res_fetch.saturating_add(item.session_resources.web_fetch_requests);
        if item.session_resources.cost_owner == CostOwner::Platform
            && let Some(money) = item.session_resources.cost
            && money.currency == AttributionCurrency::USD
        {
            has_platform_res = true;
            res_platform_usd = res_platform_usd.saturating_add(money.amount_minor);
        }
    }

    SessionUsageAttribution {
        session_id: rollup_id.into(),
        session_revision: items.len() as u64,
        pricing_snapshot_id: items.iter().find_map(|i| i.pricing_snapshot_id.clone()),
        physical_totals: totals,
        by_model: model_map.into_values().collect(),
        session_resources: SessionResourceAttribution {
            cost_owner: if has_platform_res {
                CostOwner::Platform
            } else {
                CostOwner::SelfHosted
            },
            pricing_status: if has_platform_res {
                PricingStatus::Authoritative
            } else {
                PricingStatus::ZeroMarginal
            },
            active_seconds: res_active,
            web_search_requests: res_search,
            web_fetch_requests: res_fetch,
            cost: has_platform_res.then_some(AttributedMoney::new(
                res_platform_usd,
                AttributionCurrency::USD,
            )),
        },
        cost_buckets: collect_cost_buckets(buckets),
        coverage,
    }
}

/// Action taken when a single model hits its configured token/call/cost cap.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelLimitAction {
    #[default]
    Pause,
    FallbackTo {
        model_id: String,
        target_cost_owner: CostOwner,
    },
}

/// Per-model token, call, and optional cost guardrails.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsageLimit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_non_cached_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_calls: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_cost: Option<AttributedMoney>,
    #[serde(default)]
    on_limit: ModelLimitAction,
}

impl ModelUsageLimit {
    #[must_use]
    pub fn with_max_non_cached_tokens(mut self, cap: u64) -> Self {
        self.max_non_cached_tokens = Some(cap);
        self
    }

    #[must_use]
    pub fn with_max_output_tokens(mut self, cap: u64) -> Self {
        self.max_output_tokens = Some(cap);
        self
    }

    #[must_use]
    pub fn with_max_total_tokens(mut self, cap: u64) -> Self {
        self.max_total_tokens = Some(cap);
        self
    }

    #[must_use]
    pub fn with_max_calls(mut self, cap: u64) -> Self {
        self.max_calls = Some(cap);
        self
    }

    #[must_use]
    pub fn with_max_cost(mut self, cap: AttributedMoney) -> Self {
        self.max_cost = Some(cap);
        self
    }

    #[must_use]
    pub fn with_on_limit(mut self, action: ModelLimitAction) -> Self {
        self.on_limit = action;
        self
    }

    #[must_use]
    pub const fn max_total_tokens(&self) -> Option<u64> {
        self.max_total_tokens
    }

    #[must_use]
    pub const fn max_non_cached_tokens(&self) -> Option<u64> {
        self.max_non_cached_tokens
    }

    #[must_use]
    pub const fn max_output_tokens(&self) -> Option<u64> {
        self.max_output_tokens
    }

    #[must_use]
    pub const fn max_calls(&self) -> Option<u64> {
        self.max_calls
    }

    #[must_use]
    pub const fn max_cost(&self) -> Option<AttributedMoney> {
        self.max_cost
    }

    #[must_use]
    pub const fn on_limit(&self) -> &ModelLimitAction {
        &self.on_limit
    }
}

/// Composite multi-dimensional budget guard separating platform authoritative
/// billing, user BYOK estimates, physical caps, and per-model token caps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiDimensionalBudgetPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    platform_max_list_cost_usd_minor: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    user_max_estimated_costs: Vec<AttributedMoney>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_steps: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    by_model: BTreeMap<String, ModelUsageLimit>,
    /// Explicit opt-in required before any user-owned model (BYOK/SelfHosted/
    /// Subscription) may automatically fall back to a paid Platform model.
    #[serde(default)]
    allow_paid_platform_fallback: bool,
}

impl MultiDimensionalBudgetPolicy {
    #[must_use]
    pub fn with_platform_max_list_cost_usd_minor(mut self, cap: u64) -> Self {
        self.platform_max_list_cost_usd_minor = Some(cap);
        self
    }

    #[must_use]
    pub fn with_user_max_estimated_cost(mut self, cap: AttributedMoney) -> Self {
        self.user_max_estimated_costs.push(cap);
        self
    }

    #[must_use]
    pub fn with_max_total_tokens(mut self, cap: u64) -> Self {
        self.max_total_tokens = Some(cap);
        self
    }

    #[must_use]
    pub fn with_max_steps(mut self, cap: u64) -> Self {
        self.max_steps = Some(cap);
        self
    }

    #[must_use]
    pub fn with_model_limit(mut self, model_id: impl Into<String>, limit: ModelUsageLimit) -> Self {
        self.by_model.insert(model_id.into(), limit);
        self
    }

    #[must_use]
    pub fn with_allow_paid_platform_fallback(mut self, allow: bool) -> Self {
        self.allow_paid_platform_fallback = allow;
        self
    }

    #[must_use]
    pub const fn platform_max_list_cost_usd_minor(&self) -> Option<u64> {
        self.platform_max_list_cost_usd_minor
    }

    #[must_use]
    pub const fn allow_paid_platform_fallback(&self) -> bool {
        self.allow_paid_platform_fallback
    }
}

/// Preflight diagnostic returned when a budget policy cannot cover the selected models.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetPreflightDiagnostic {
    code: String,
    message: String,
}

impl BudgetPreflightDiagnostic {
    #[must_use]
    pub fn code(&self) -> &str {
        &self.code
    }

    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

/// Fail-closed preflight check: refuses silent `$0` illusions when a monetary
/// USD budget is configured against exclusively unpriced or subscription models.
#[must_use]
pub fn validate_budget_preflight(
    policy: &MultiDimensionalBudgetPolicy,
    planned_models: &[(String, CostOwner, PricingStatus)],
) -> Vec<BudgetPreflightDiagnostic> {
    let mut diagnostics = Vec::new();
    if policy.platform_max_list_cost_usd_minor == Some(0) {
        diagnostics.push(BudgetPreflightDiagnostic {
            code: "invalid_zero_budget".into(),
            message: "platform_max_list_cost_usd_minor must be greater than zero".into(),
        });
    }
    if policy.platform_max_list_cost_usd_minor.is_some()
        && !planned_models.is_empty()
        && planned_models
            .iter()
            .all(|(_, owner, status)| !owner.is_platform() || *status == PricingStatus::Unpriced)
    {
        diagnostics.push(BudgetPreflightDiagnostic {
            code: "unpriced_budget_mismatch".into(),
            message: "platform_max_list_cost_usd_minor cannot meter non-platform or unpriced models; configure max_total_tokens, max_steps, or user_max_estimated_costs instead".into(),
        });
    }
    for (model_id, limit) in &policy.by_model {
        if let ModelLimitAction::FallbackTo {
            model_id: target_model,
            target_cost_owner,
        } = &limit.on_limit
        {
            let source_is_user = planned_models
                .iter()
                .any(|(m, owner, _)| m == model_id && owner.is_user_owned());
            if source_is_user
                && target_cost_owner.is_platform()
                && !policy.allow_paid_platform_fallback
            {
                diagnostics.push(BudgetPreflightDiagnostic {
                    code: "paid_platform_fallback_requires_opt_in".into(),
                    message: format!(
                        "fallback from user-owned `{model_id}` to paid platform `{target_model}` requires allow_paid_platform_fallback=true"
                    ),
                });
            }
        }
    }
    diagnostics
}

/// Deterministic evaluation verdict for a composite budget policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum BudgetEvaluationVerdict {
    WithinBudget,
    Pause {
        trigger: String,
        detail: String,
    },
    Fallback {
        from_model: String,
        to_model: String,
        target_cost_owner: CostOwner,
        trigger: String,
    },
    PaidFallbackBlocked {
        from_model: String,
        to_model: String,
        trigger: String,
    },
}

fn aggregate_per_model(
    attribution: &SessionUsageAttribution,
) -> BTreeMap<&str, (SessionModelUsage, u64, CostOwner, Option<AttributedMoney>)> {
    let mut per_model: BTreeMap<
        &str,
        (SessionModelUsage, u64, CostOwner, Option<AttributedMoney>),
    > = BTreeMap::new();
    for entry in &attribution.by_model {
        let slot = per_model.entry(entry.model_id.as_str()).or_insert((
            SessionModelUsage::default(),
            0,
            entry.cost_owner,
            None,
        ));
        slot.0.input_tokens = slot
            .0
            .input_tokens
            .saturating_add(entry.tokens.input_tokens);
        slot.0.output_tokens = slot
            .0
            .output_tokens
            .saturating_add(entry.tokens.output_tokens);
        slot.0.cache_read_tokens = slot
            .0
            .cache_read_tokens
            .saturating_add(entry.tokens.cache_read_tokens);
        slot.0.cache_creation_tokens = slot
            .0
            .cache_creation_tokens
            .saturating_add(entry.tokens.cache_creation_tokens);
        slot.1 = slot.1.saturating_add(entry.calls);
        if let Some(money) = entry.cost {
            slot.3 = Some(match slot.3 {
                Some(prev) if prev.currency == money.currency => AttributedMoney::new(
                    prev.amount_minor.saturating_add(money.amount_minor),
                    prev.currency,
                ),
                _ => money,
            });
        }
    }
    per_model
}

fn evaluate_model_limits(
    policy: &MultiDimensionalBudgetPolicy,
    attribution: &SessionUsageAttribution,
) -> BudgetEvaluationVerdict {
    let per_model = aggregate_per_model(attribution);
    for (model_id, limit) in &policy.by_model {
        let Some(&(usage, calls, source_owner, cost)) = per_model.get(model_id.as_str()) else {
            continue;
        };
        let hit_reason = if let Some(cap) = limit.max_non_cached_tokens
            && model_non_cached_tokens(usage) >= cap
        {
            Some(format!("by_model:{model_id}:max_non_cached_tokens"))
        } else if let Some(cap) = limit.max_output_tokens
            && usage.output_tokens >= cap
        {
            Some(format!("by_model:{model_id}:max_output_tokens"))
        } else if let Some(cap) = limit.max_total_tokens
            && model_total_tokens(usage) >= cap
        {
            Some(format!("by_model:{model_id}:max_total_tokens"))
        } else if let Some(cap) = limit.max_calls
            && calls >= cap
        {
            Some(format!("by_model:{model_id}:max_calls"))
        } else if let (Some(cap), Some(actual)) = (limit.max_cost, cost)
            && actual.currency == cap.currency
            && actual.amount_minor >= cap.amount_minor
        {
            Some(format!("by_model:{model_id}:max_cost"))
        } else {
            None
        };

        if let Some(trigger) = hit_reason {
            return match &limit.on_limit {
                ModelLimitAction::Pause => BudgetEvaluationVerdict::Pause {
                    trigger: trigger.clone(),
                    detail: format!("model `{model_id}` hit limit `{trigger}`"),
                },
                ModelLimitAction::FallbackTo {
                    model_id: target_model,
                    target_cost_owner,
                } => {
                    if source_owner.is_user_owned()
                        && target_cost_owner.is_platform()
                        && !policy.allow_paid_platform_fallback
                    {
                        BudgetEvaluationVerdict::PaidFallbackBlocked {
                            from_model: model_id.clone(),
                            to_model: target_model.clone(),
                            trigger,
                        }
                    } else {
                        BudgetEvaluationVerdict::Fallback {
                            from_model: model_id.clone(),
                            to_model: target_model.clone(),
                            target_cost_owner: *target_cost_owner,
                            trigger,
                        }
                    }
                }
            };
        }
    }
    BudgetEvaluationVerdict::WithinBudget
}

/// Evaluate current [`SessionUsageAttribution`] and step count against a
/// [`MultiDimensionalBudgetPolicy`].
#[must_use]
pub fn evaluate_budget_policy(
    policy: &MultiDimensionalBudgetPolicy,
    attribution: &SessionUsageAttribution,
    steps_used: u64,
) -> BudgetEvaluationVerdict {
    if let Some(cap) = policy.platform_max_list_cost_usd_minor {
        let platform_usd: u64 = attribution
            .cost_buckets
            .iter()
            .filter(|b| {
                b.cost_owner == CostOwner::Platform
                    && b.pricing_status == PricingStatus::Authoritative
                    && b.currency == AttributionCurrency::USD
            })
            .map(|b| b.amount_minor)
            .sum();
        if platform_usd >= cap {
            return BudgetEvaluationVerdict::Pause {
                trigger: "platform:max_list_cost_usd".into(),
                detail: format!("platform authoritative USD cost {platform_usd} >= cap {cap}"),
            };
        }
    }

    for user_cap in &policy.user_max_estimated_costs {
        let user_sum: u64 = attribution
            .cost_buckets
            .iter()
            .filter(|b| {
                b.cost_owner == CostOwner::Byok
                    && b.pricing_status == PricingStatus::Estimated
                    && b.currency == user_cap.currency
            })
            .map(|b| b.amount_minor)
            .sum();
        if user_sum >= user_cap.amount_minor {
            return BudgetEvaluationVerdict::Pause {
                trigger: format!("user:max_estimated_cost_{:?}", user_cap.currency),
                detail: format!(
                    "BYOK estimated {:?} cost {user_sum} >= cap {}",
                    user_cap.currency, user_cap.amount_minor
                ),
            };
        }
    }

    if let Some(max_tokens) = policy.max_total_tokens
        && attribution.physical_totals.total_tokens() >= max_tokens
    {
        return BudgetEvaluationVerdict::Pause {
            trigger: "physical:max_total_tokens".into(),
            detail: format!(
                "total tokens {} >= cap {max_tokens}",
                attribution.physical_totals.total_tokens()
            ),
        };
    }

    if let Some(max_steps) = policy.max_steps
        && steps_used >= max_steps
    {
        return BudgetEvaluationVerdict::Pause {
            trigger: "physical:max_steps".into(),
            detail: format!("steps {steps_used} >= cap {max_steps}"),
        };
    }

    evaluate_model_limits(policy, attribution)
}

/// Validate a monotonic budget increase on resume (`new_limit > consumed`).
pub fn validate_budget_increase(consumed_minor: u64, new_limit_minor: u64) -> Result<(), String> {
    if new_limit_minor == 0 {
        return Err("updated budget limit must be greater than zero".into());
    }
    if new_limit_minor <= consumed_minor {
        return Err(format!(
            "updated budget limit ({new_limit_minor}) must be strictly greater than consumed ({consumed_minor})"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::budget::ManagedRuntimeListRates;

    fn sample_platform_snapshot() -> ManagedListPriceSnapshot {
        ManagedListPriceSnapshot {
            snapshot_id: "snap-2026-12".into(),
            version: 1,
            effective_at_unix_ms: 1_700_000_000_000,
            arithmetic_version: 1,
            model_rates: BTreeMap::from([(
                "claude-sonnet-4-6".into(),
                ManagedTokenListRates {
                    input_micros_per_million: 3_000_000,
                    output_micros_per_million: 15_000_000,
                    cache_read_micros_per_million: 300_000,
                    cache_creation_micros_per_million: 3_750_000,
                },
            )]),
            runtime_rates: ManagedRuntimeListRates {
                active_micros_per_million_seconds: 22_222_222,
                web_fetch_micros_per_request: 0,
                web_search_micros_per_request: 10_000,
            },
            fingerprint: "fp-1".into(),
        }
    }

    fn sample_reference_card() -> ReferencePriceCard {
        ReferencePriceCard::new(
            Some("user-card-v1".into()),
            BTreeMap::from([(
                "deepseek-chat".into(),
                ReferenceModelRates::new(
                    AttributionCurrency::CNY,
                    2_000_000,
                    8_000_000,
                    200_000,
                    2_000_000,
                ),
            )]),
        )
    }

    #[test]
    fn t1_segregates_platform_byok_self_hosted_and_subscription_without_mixing_ledgers() {
        let snap = sample_platform_snapshot();
        let card = sample_reference_card();
        let specs = vec![
            ModelAttributionSpec::new(
                "claude-sonnet-4-6",
                "native:anthropic",
                UsageRole::Executor,
                CostOwner::Platform,
                3,
                SessionModelUsage {
                    input_tokens: 100_000,
                    output_tokens: 20_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            ),
            ModelAttributionSpec::new(
                "deepseek-chat",
                "byok:deepseek",
                UsageRole::Judge,
                CostOwner::Byok,
                2,
                SessionModelUsage {
                    input_tokens: 500_000,
                    output_tokens: 100_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            ),
            ModelAttributionSpec::new(
                "ollama/qwen3-32b",
                "local:ollama",
                UsageRole::Compactor,
                CostOwner::SelfHosted,
                1,
                SessionModelUsage {
                    input_tokens: 50_000,
                    output_tokens: 5_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            ),
            ModelAttributionSpec::new(
                "gemini-4-neon",
                "acp:agy",
                UsageRole::Advisor,
                CostOwner::Subscription,
                1,
                SessionModelUsage {
                    input_tokens: 30_000,
                    output_tokens: 4_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            ),
        ];
        let usage = SessionUsage {
            active_seconds: 1800,
            web_search_requests: 2,
            ..SessionUsage::default()
        };

        let attr = project_session_usage_attribution(
            "ses_mix_1",
            4,
            &specs,
            &usage,
            CostOwner::Platform,
            Some(&snap),
            Some(&card),
        )
        .unwrap();

        let platform_bucket = attr
            .cost_buckets()
            .iter()
            .find(|b| b.cost_owner() == CostOwner::Platform)
            .expect("platform bucket present");
        assert_eq!(
            platform_bucket.pricing_status(),
            PricingStatus::Authoritative
        );
        assert_eq!(platform_bucket.currency(), AttributionCurrency::USD);
        assert_eq!(platform_bucket.amount_minor(), 66);

        let byok_bucket = attr
            .cost_buckets()
            .iter()
            .find(|b| b.cost_owner() == CostOwner::Byok)
            .expect("byok bucket present");
        assert_eq!(byok_bucket.pricing_status(), PricingStatus::Estimated);
        assert_eq!(byok_bucket.currency(), AttributionCurrency::CNY);
        assert_eq!(byok_bucket.amount_minor(), 180);

        assert_eq!(attr.coverage().priced_tokens(), 120_000 + 600_000);
        assert_eq!(attr.coverage().zero_marginal_tokens(), 55_000);
        assert_eq!(attr.coverage().unpriced_tokens(), 34_000);
        assert_eq!(attr.physical_totals().total_tokens(), 809_000);
        assert_eq!(attr.physical_totals().calls(), 7);
    }

    #[test]
    fn t2_merge_usage_attributions_is_associative_and_commutative() {
        let snap = sample_platform_snapshot();
        let card = sample_reference_card();
        let s1 = project_session_usage_attribution(
            "s1",
            1,
            &[ModelAttributionSpec::new(
                "claude-sonnet-4-6",
                "native:anthropic",
                UsageRole::Executor,
                CostOwner::Platform,
                2,
                SessionModelUsage {
                    input_tokens: 100_000,
                    output_tokens: 10_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            )],
            &SessionUsage::default(),
            CostOwner::Platform,
            Some(&snap),
            Some(&card),
        )
        .unwrap();
        let s2 = project_session_usage_attribution(
            "s2",
            1,
            &[ModelAttributionSpec::new(
                "deepseek-chat",
                "byok:deepseek",
                UsageRole::Dream,
                CostOwner::Byok,
                1,
                SessionModelUsage {
                    input_tokens: 200_000,
                    output_tokens: 50_000,
                    cache_read_tokens: 0,
                    cache_creation_tokens: 0,
                },
            )],
            &SessionUsage::default(),
            CostOwner::SelfHosted,
            Some(&snap),
            Some(&card),
        )
        .unwrap();

        let forward = merge_usage_attributions("wf-1", &[s1.clone(), s2.clone()]);
        let reverse = merge_usage_attributions("wf-1", &[s2, s1]);
        assert_eq!(forward.physical_totals(), reverse.physical_totals());
        assert_eq!(forward.cost_buckets(), reverse.cost_buckets());
        assert_eq!(forward.coverage(), reverse.coverage());
        assert_eq!(forward.by_model(), reverse.by_model());
    }

    #[test]
    fn t3_per_model_non_cached_token_guard_ignores_cheap_cache_reads_and_triggers_precisely() {
        let attr = project_session_usage_attribution(
            "ses_cache",
            1,
            &[ModelAttributionSpec::new(
                "claude-opus-4-8",
                "native:anthropic",
                UsageRole::Executor,
                CostOwner::Platform,
                4,
                SessionModelUsage {
                    input_tokens: 80_000,
                    output_tokens: 20_000,
                    cache_read_tokens: 5_000_000,
                    cache_creation_tokens: 50_000,
                },
            )],
            &SessionUsage::default(),
            CostOwner::Platform,
            None,
            None,
        )
        .unwrap();

        let policy = MultiDimensionalBudgetPolicy::default().with_model_limit(
            "claude-opus-4-8",
            ModelUsageLimit::default()
                .with_max_non_cached_tokens(200_000)
                .with_max_output_tokens(40_000)
                .with_max_calls(10),
        );
        assert_eq!(
            evaluate_budget_policy(&policy, &attr, 4),
            BudgetEvaluationVerdict::WithinBudget
        );

        let tighter = policy.with_model_limit(
            "claude-opus-4-8",
            ModelUsageLimit::default()
                .with_max_non_cached_tokens(150_000)
                .with_max_output_tokens(40_000)
                .with_max_calls(10),
        );
        assert!(matches!(
            evaluate_budget_policy(&tighter, &attr, 4),
            BudgetEvaluationVerdict::Pause { trigger, .. }
                if trigger == "by_model:claude-opus-4-8:max_non_cached_tokens"
        ));
    }

    #[test]
    fn t4_paid_platform_fallback_is_blocked_without_explicit_opt_in() {
        let attr = project_session_usage_attribution(
            "ses_byok",
            1,
            &[ModelAttributionSpec::new(
                "deepseek-chat",
                "byok:deepseek",
                UsageRole::Executor,
                CostOwner::Byok,
                10,
                SessionModelUsage {
                    input_tokens: 100_000,
                    output_tokens: 50_000,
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

        let policy = MultiDimensionalBudgetPolicy::default()
            .with_allow_paid_platform_fallback(false)
            .with_model_limit(
                "deepseek-chat",
                ModelUsageLimit::default().with_max_calls(10).with_on_limit(
                    ModelLimitAction::FallbackTo {
                        model_id: "claude-sonnet-4-6".into(),
                        target_cost_owner: CostOwner::Platform,
                    },
                ),
            );
        assert!(matches!(
            evaluate_budget_policy(&policy, &attr, 10),
            BudgetEvaluationVerdict::PaidFallbackBlocked { from_model, to_model, .. }
                if from_model == "deepseek-chat" && to_model == "claude-sonnet-4-6"
        ));

        let opted_in = policy.with_allow_paid_platform_fallback(true);
        assert!(matches!(
            evaluate_budget_policy(&opted_in, &attr, 10),
            BudgetEvaluationVerdict::Fallback { from_model, to_model, target_cost_owner: CostOwner::Platform, .. }
                if from_model == "deepseek-chat" && to_model == "claude-sonnet-4-6"
        ));
    }

    #[test]
    fn t5_t6_preflight_catches_unpriced_budget_mismatch_and_enforces_monotonic_increase() {
        let policy =
            MultiDimensionalBudgetPolicy::default().with_platform_max_list_cost_usd_minor(500);
        let diags = validate_budget_preflight(
            &policy,
            &[(
                "gemini-4-neon".into(),
                CostOwner::Subscription,
                PricingStatus::Unpriced,
            )],
        );
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code(), "unpriced_budget_mismatch");

        assert!(validate_budget_increase(100, 0).is_err());
        assert!(validate_budget_increase(100, 100).is_err());
        assert!(validate_budget_increase(100, 101).is_ok());
    }
}
