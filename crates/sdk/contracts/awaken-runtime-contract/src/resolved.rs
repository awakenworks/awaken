// @formal entrypoint config.inference_access_resolved_once_at_publication
// @formal entrypoint model_advisor.never_substitutes_for_primary_admission_or_duplicates_a_binding
// @formal entrypoint model_geography.every_attempt_candidate_requires_exact_processing_evidence
// @formal entrypoint model_route.fallback_preserves_the_complete_publication_pin
// @formal entrypoint worker.durable_dispatch_contains_no_plaintext_secret
// @formal evidence model_binding.constructor_and_wire_share_one_admission
use std::collections::{BTreeMap, BTreeSet};

use awaken_agent_contract::AcpSessionConfiguration;
use serde::{Deserialize, Serialize};

use awaken_tool_contract::tool_discovery::ToolSearchLimit;

fn is_default_delegation_limits(
    limits: &awaken_agent_contract::agent::delegation::DelegationLimits,
) -> bool {
    limits == &awaken_agent_contract::agent::delegation::DelegationLimits::default()
}

/// The content address of a resolved catalog: `sha256` of the canonical config.
/// It is **derived, not chosen** — a producer (`awaken-config-store::compile`)
/// computes it and stamps it into the snapshot and the install; the runtime only
/// re-checks the parts agree (fail-closed). The public field exists for transport
/// and deserialization, not for authoring: never hand-pick a value here — compile
/// a config instead, or the runtime's resolution will reject the mismatch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CatalogFingerprint(pub String);

/// Publication-pinned ACP execution evidence shared by provider-routed and
/// backend-owned launches. One shape owns both capability proof and native
/// Session intent so the two provisioning modes cannot drift.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpExecutionProfile {
    /// Catalog-declared alias delivery, frozen by Control; old snapshots fail closed.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub supports_tool_aliases: bool,
    #[serde(default)]
    pub capability_fingerprint: String,
    #[serde(default)]
    pub capability_adapter_version: String,
    #[serde(default, skip_serializing_if = "AcpSessionConfiguration::is_empty")]
    pub session_configuration: AcpSessionConfiguration,
}

/// The one typed codec for the ACP-owned section of an Agent publication.
///
/// This is authoring intent carried across the config/runtime boundary, not
/// discovered capability and not launch policy. Keeping the codec in the
/// neutral runtime contract prevents the ACP executor and Runtime Host from
/// maintaining parallel JSON readers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpSpec {
    /// The external CLI's own compaction window in tokens. Omission preserves
    /// the adapter default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_window: Option<u64>,
    /// Legacy publication projection of MCP routes. New authoring owns MCP in
    /// `AgentBindings`; this field remains the single compatibility codec until
    /// every persisted publication has crossed that typed boundary.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mcp_servers: Vec<AcpMcpServer>,
}

impl AcpSpec {
    /// Decode `plugin_config["acp"]` once for every consuming bounded context.
    ///
    /// Historical publications were fail-soft per field, so one malformed MCP
    /// list must not hide an independently valid compaction window.
    #[must_use]
    pub fn from_plugin_config(plugin_config: &BTreeMap<String, serde_json::Value>) -> Self {
        let Some(acp) = plugin_config.get("acp") else {
            return Self::default();
        };
        Self {
            compact_window: acp
                .get("compact_window")
                .and_then(serde_json::Value::as_u64),
            mcp_servers: acp
                .get("mcp_servers")
                .and_then(|value| serde_json::from_value::<Vec<AcpMcpServer>>(value.clone()).ok())
                .unwrap_or_default(),
        }
    }

    /// Encode the ACP-owned fields back into an existing plugin configuration.
    ///
    /// Unknown ACP keys and every non-ACP plugin section are preserved exactly;
    /// only this codec's two owned keys are replaced or removed. This makes the
    /// typed view usable by authoring without creating a parallel settings wire.
    #[must_use]
    pub fn into_plugin_config(
        self,
        mut plugin_config: BTreeMap<String, serde_json::Value>,
    ) -> BTreeMap<String, serde_json::Value> {
        let mut acp = plugin_config
            .remove("acp")
            .and_then(|value| value.as_object().cloned())
            .unwrap_or_default();
        match self.compact_window {
            Some(window) => {
                acp.insert("compact_window".into(), serde_json::Value::from(window));
            }
            None => {
                acp.remove("compact_window");
            }
        }
        if self.mcp_servers.is_empty() {
            // A historical or future route shape that this version cannot decode
            // remains owned by its original wire, not silently deleted. A valid
            // current list can be explicitly cleared.
            let existing_is_unknown = acp.get("mcp_servers").is_some_and(|value| {
                serde_json::from_value::<Vec<AcpMcpServer>>(value.clone()).is_err()
            });
            if !existing_is_unknown {
                acp.remove("mcp_servers");
            }
        } else {
            acp.insert(
                "mcp_servers".into(),
                serde_json::to_value(self.mcp_servers)
                    .expect("AcpMcpServer is an infallible JSON value"),
            );
        }
        if !acp.is_empty() {
            plugin_config.insert("acp".into(), serde_json::Value::Object(acp));
        }
        plugin_config
    }
}

/// A secret-free MCP route delivered to an external ACP adapter.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpMcpServer {
    pub name: String,
    pub transport: AcpMcpTransport,
}

/// The transport coordinates for one ACP-visible MCP route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AcpMcpTransport {
    Stdio { command: String, args: Vec<String> },
    Http { url: String },
}

/// Provider-facing endpoint facts frozen into a complete model candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferenceEndpoint {
    pub adapter_kind: String,
    /// Exact catalog protocol. Empty only for legacy snapshots that predate
    /// protocol pinning; modern provider realization must not infer it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub api_dialect: String,
    pub base_url: String,
    pub upstream_model: String,
    /// Immutable provider realization of a processing-geography requirement.
    /// Absence means this route makes no additional processing guarantee.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processing_placement: Option<InferencePlacement>,
}

/// Closed provider behavior for an otherwise unspecified reasoning request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnspecifiedReasoning {
    #[default]
    ProviderDefault,
    Disabled,
}

impl UnspecifiedReasoning {
    #[must_use]
    const fn is_provider_default(&self) -> bool {
        matches!(self, Self::ProviderDefault)
    }
}

/// Whether a route's model may be sent image blocks returned by tools. Compiled
/// once from the catalog at publication, per candidate, because a fallback may
/// be a different model from the one the session started on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageInput {
    /// The model accepts images, or the catalog does not say. Unspecified stays
    /// permissive, as model modalities always have.
    #[default]
    Accepted,
    /// The catalog declares that this model does not accept images.
    Rejected,
}

impl ImageInput {
    #[must_use]
    const fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted)
    }
}

/// Provider-route execution facts that are orthogonal to endpoint and
/// credential selection. Grouping them prevents constructors from expressing
/// this one policy as an error-prone sequence of positional arguments.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProviderExecutionProfile {
    pub unspecified_reasoning: UnspecifiedReasoning,
    pub acp: Option<AcpExecutionProfile>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InferencePlacement {
    pub geography: crate::agent_bindings::InferenceGeography,
    pub mechanism: InferencePlacementMechanism,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferencePlacementMechanism {
    /// The provider-native request body must carry the trusted geography.
    AnthropicRequestBody,
    /// The exact frozen endpoint, deployment, or inference-profile model id
    /// already enforces the geography, so the provider body stays unchanged.
    FrozenRegionalRoute,
}

impl InferencePlacementMechanism {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AnthropicRequestBody => "anthropic_request_body",
            Self::FrozenRegionalRoute => "frozen_regional_route",
        }
    }
}

impl std::str::FromStr for InferencePlacementMechanism {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "anthropic_request_body" => Ok(Self::AnthropicRequestBody),
            "frozen_regional_route" => Ok(Self::FrozenRegionalRoute),
            other => Err(format!(
                "unsupported inference placement mechanism `{other}`"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedSpec {
    pub catalog_fingerprint: CatalogFingerprint,
    /// The agent's instructions: the behavior text the runtime injects as the
    /// leading system message of every inference request. Part of the resolved
    /// decision surface (data-only, G3); empty means the run carries no
    /// agent-level system message.
    pub instructions: String,
    /// Optional ceiling on model/tool loop steps for one run. None adds no
    /// step ceiling; a positive value retains the finite MaxSteps behavior.
    /// Numeric serialization is unchanged for existing publication fingerprints.
    /// Budgets, cancellation and backend constraints are independent.
    #[serde(default, deserialize_with = "crate::deserialize_max_steps")]
    pub max_steps: Option<usize>,
    /// Run-scoped depth, parallelism, and total child limits. The target Agent's
    /// own resolved value applies when that child delegates again.
    #[serde(default, skip_serializing_if = "is_default_delegation_limits")]
    pub delegation_limits: awaken_agent_contract::agent::delegation::DelegationLimits,
    pub model_binding: ResolvedModelCandidate,
    /// Ordered pool fallbacks tried *after* [`model_binding`](Self::model_binding)
    /// when a candidate fails cleanly (retryable-exhausted or its circuit is open)
    /// and no partial has been committed for the step. Empty for a single-model
    /// agent — unchanged behavior. `#[serde(default)]` keeps older snapshots and
    /// the 40+ existing constructions loadable without carrying the field.
    /// Part of the resolved decision surface (data-only, G3): a pool change is a
    /// config change, so it flows through resolution and the catalog fingerprint.
    #[serde(default)]
    pub model_candidates: Vec<ResolvedModelCandidate>,
    pub tool_descriptors: Vec<ToolDescriptor>,
    pub plugin_ids: Vec<String>,
    /// Per-plugin configuration, keyed by plugin id. Raw JSON so the runtime
    /// carries it across the config→runtime edge without naming any plugin's
    /// config type (data-only, G3). A plugin whose id is absent runs with its
    /// defaults; a plugin reads only its own section at resolve.
    #[serde(default)]
    pub plugin_config: crate::agent_bindings::ResolvedConfiguration,
    /// How the model-visible context window is bounded before each inference.
    /// Part of the resolved decision surface (data-only, G3). Defaults to
    /// [`ContextPolicy::KeepAll`] so an unset config sends the whole transcript
    /// (unchanged behavior); `#[serde(default)]` keeps older snapshots loadable.
    #[serde(default)]
    pub context_policy: ContextPolicy,
    /// How this agent's tools are presented to the model (ADR-0053): per-tool alias /
    /// appearance/exposure override, keyed by canonical id (catalog or MCP). Empty for
    /// an agent with no overrides — the tool face is then byte-identical to before, so
    /// `#[serde(default)]` keeps the 40+ existing snapshot constructions loadable.
    #[serde(default)]
    pub tool_presentation: ToolPresentation,
}

impl ResolvedSpec {
    /// Return one complete publication-pinned route by stable primary/fallback
    /// ordinal. The selector returns the original candidate by reference, so no
    /// binding or provisioning axis can be reconstructed from a different route.
    #[must_use]
    pub fn pinned_model_candidate_at(&self, ordinal: usize) -> Option<&ResolvedModelCandidate> {
        crate::model_routing::pinned_candidate_at(
            &self.model_binding,
            &self.model_candidates,
            ordinal,
        )
    }

    /// Ordered published candidates eligible for one execution request. A
    /// nonblank override scopes by model while retaining every published route
    /// for that model; absent/blank retains primary plus all fallbacks.
    #[must_use]
    pub fn execution_candidates(
        &self,
        model_ref_override: Option<&str>,
    ) -> Vec<&ResolvedModelCandidate> {
        let selected = model_ref_override.filter(|model| !model.is_empty());
        (0..=self.model_candidates.len())
            .filter_map(|ordinal| self.pinned_model_candidate_at(ordinal))
            .filter(|candidate| {
                selected.is_none_or(|model| candidate.binding.identity().1 == model)
            })
            .collect()
    }

    /// Complete candidate set whose credentials and executor routes must be
    /// realized for one attempt. The advisor is not a model-pool fallback, but
    /// it executes inside the same attempt and therefore shares the attempt's
    /// claim fence and credential evidence. An identical advisor binding is
    /// de-duplicated; publication rejects a same-binding/different-route pair.
    #[must_use]
    pub fn attempt_candidates(
        &self,
        model_ref_override: Option<&str>,
    ) -> Vec<&ResolvedModelCandidate> {
        let mut candidates = self.execution_candidates(model_ref_override);
        let advisor = self
            .plugin_config
            .agent
            .advisor
            .as_ref()
            .map(|advisor| &advisor.candidate);
        let advisor_is_duplicate = advisor_binding_is_duplicate(
            candidates.iter().map(|candidate| &candidate.binding),
            advisor.map(|advisor| &advisor.binding),
        );
        if advisor_candidate_is_admitted(
            !candidates.is_empty(),
            advisor.is_some(),
            advisor_is_duplicate,
        ) {
            candidates.push(advisor.expect("advisor admission requires a candidate"));
        }
        candidates
    }

    /// The ordered model bindings this run may use: the primary
    /// [`model_binding`](Self::model_binding) first, then any pool fallbacks in
    /// [`model_candidates`](Self::model_candidates). A single-model agent yields
    /// exactly one. The engine tries them in order, failing over to the next only
    /// on a clean pre-commit failure of the current one (never mid-stream).
    #[must_use]
    pub fn candidate_bindings(&self) -> Vec<&ModelBinding> {
        (0..=self.model_candidates.len())
            .filter_map(|ordinal| self.pinned_model_candidate_at(ordinal))
            .map(|candidate| &candidate.binding)
            .collect()
    }

    /// The complete publication-pinned candidate for `binding`. Provisioning uses
    /// this exact lookup so two routes for the same upstream model cannot share
    /// credential or endpoint state accidentally.
    #[must_use]
    pub fn candidate_for_binding(&self, binding: &ModelBinding) -> Option<&ResolvedModelCandidate> {
        std::iter::once(&self.model_binding)
            .chain(self.model_candidates.iter())
            .chain(
                self.plugin_config
                    .agent
                    .advisor
                    .as_ref()
                    .map(|advisor| &advisor.candidate),
            )
            .find(|candidate| &candidate.binding == binding)
    }

    /// The first complete published candidate whose model id matches an explicit
    /// run override. The override is a model selector, never a route selector.
    #[must_use]
    pub fn candidate_for_model(&self, model_ref: &str) -> Option<&ResolvedModelCandidate> {
        std::iter::once(&self.model_binding)
            .chain(self.model_candidates.iter())
            .find(|candidate| candidate.binding.identity().1 == model_ref)
    }

    /// Select the ordered subset for one model from this ephemeral resolved view.
    ///
    /// The durable, content-addressed snapshot remains untouched. Selection is
    /// fail-closed: `false` means the requested model was not published and no
    /// state changed. A successful explicit selection retains every published
    /// candidate for that model in publication order. This preserves account/route
    /// failover without allowing execution to leave the model selected for this run.
    pub fn select_execution_model(&mut self, model_ref: &str) -> bool {
        let mut selected = std::iter::once(&self.model_binding)
            .chain(self.model_candidates.iter())
            .filter(|candidate| candidate.binding.identity().1 == model_ref)
            .cloned()
            .collect::<Vec<_>>();
        if selected.is_empty() {
            return false;
        }
        self.model_binding = selected.remove(0);
        self.model_candidates = selected;
        true
    }
}

/// Whether the Advisor's route is one an already-published candidate occupies.
///
/// This is the derivation behind `advisor_is_duplicate`, named so a proof can
/// reach it: the de-duplication is a `ModelBinding` equality, and that equality
/// is the whole reason a blank coordinate must never enter a binding (two
/// candidates on *different* provider accounts would compare equal). An absent
/// Advisor duplicates nothing.
#[must_use]
fn advisor_binding_is_duplicate<'a>(
    mut candidates: impl Iterator<Item = &'a ModelBinding>,
    advisor: Option<&ModelBinding>,
) -> bool {
    advisor.is_some_and(|advisor| candidates.any(|binding| binding == advisor))
}

/// Representation-free admission relation for the auxiliary Advisor route.
/// An Advisor never creates primary admission and an identical binding never
/// spends a second credential/claim slot.
#[must_use]
const fn advisor_candidate_is_admitted(
    primary_admitted: bool,
    advisor_present: bool,
    advisor_is_duplicate: bool,
) -> bool {
    primary_admitted && advisor_present && !advisor_is_duplicate
}

mod backend;

pub use backend::{
    A2A_RUNTIME_CAPABILITY, A2aBackend, AcpBackend, Backend, InvalidBackendRef,
    NATIVE_RUNTIME_CAPABILITY, durable_operator_requirement, execution_capability,
    is_durable_operator_capability,
};

/// How the model-visible context window is bounded before each inference.
///
/// The policy trims a *view* of the transcript that goes to the model; the
/// committed history stays whole (G13). A separate summarizing compactor may
/// later replace old Steps with a summary — this is the cheap, lossy alternative
/// that just drops them from the request.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ContextPolicy {
    /// Send the whole transcript on every inference Step (no bound).
    #[default]
    KeepAll,
    /// Rolling window: keep every leading system message, then only the last
    /// `keep_last` non-system messages; older non-system messages are dropped
    /// from the request view. `keep_last == 0` keeps only the system prefix.
    KeepLast { keep_last: usize },
}

mod model_binding;

pub use model_binding::{ExactModelRef, InvalidModelBinding, ModelBinding, ProviderIdentityRef};

/// Whether an external backend keeps its own default model or receives the exact
/// model id frozen in the publication. This remains explicit in the immutable
/// candidate; an empty model string is never interpreted as policy by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendModelSelection {
    Default,
    Exact,
}

/// How one exact published Provider candidate obtains access. This is a
/// provider-neutral execution fact: it is neither catalog provenance nor a
/// commercial funding decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProviderAccessKind {
    /// Call the published endpoint directly, optionally using the exact
    /// Workspace credential frozen beside the candidate.
    Direct,
    /// Ask the installed broker to authorize and materialize the exact route.
    Brokered,
}

/// The provisioning facts for one published model candidate. This is snapshot
/// data, not secret material and not an IAM decision. Local endpoints, gateways,
/// and provider SaaS use `Provider`; a trusted local ACP agent uses
/// `BackendOwned`; a remote A2A agent uses `Remote`; only an explicitly
/// installed in-process executor uses `HostExecutor`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ModelProvisioning {
    /// Direct/test composition with an executor installed by the host. Published
    /// provider configurations never fall back to this variant.
    #[default]
    HostExecutor,
    /// An external backend owns endpoint, account, refresh, and credential
    /// material. Awaken pins only the exact Worker-local liveness reference and
    /// the model-selection policy; it never materializes this credential.
    BackendOwned {
        credential: awaken_agent_contract::credential::CredentialRef,
        model_selection: BackendModelSelection,
        /// Exact live ACP capability profile validated at publication. Empty
        /// legacy values fail closed in placement and launch.
        #[serde(flatten)]
        acp: AcpExecutionProfile,
    },
    /// Exact provider route and credential delivery frozen by publication.
    Provider {
        provider_ref: String,
        route_ref: String,
        /// Explicit access-source axis. Credential presence and route naming
        /// are never interpreted as access-source evidence.
        access_kind: ProviderAccessKind,
        /// Opaque ownership coordinate for the pinned credential. It denotes a
        /// Workspace today but deliberately carries no action/capability: scope
        /// range and authorization function remain orthogonal.
        scope_id: awaken_agent_contract::ScopeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential: Option<Box<awaken_agent_contract::credential::CredentialAccess>>,
        endpoint: Box<crate::InferenceEndpoint>,
        /// Explicit behavior when an Agent leaves reasoning effort unspecified.
        /// Provider-specific wire fields are derived by the transport adapter;
        /// raw JSON never crosses this immutable route boundary.
        #[serde(
            default,
            skip_serializing_if = "UnspecifiedReasoning::is_provider_default"
        )]
        unspecified_reasoning: UnspecifiedReasoning,
        /// Whether this route's model accepts images from tool results. Absent
        /// on the wire when accepted, so existing route fingerprints are stable.
        #[serde(default, skip_serializing_if = "ImageInput::is_accepted")]
        image_input: ImageInput,
        /// Present only when an external ACP executor consumes this Provider
        /// route. Native execution leaves it absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        acp: Option<Box<AcpExecutionProfile>>,
    },
    /// Exact remote-counterparty credential delivery frozen by publication.
    ///
    /// The endpoint remains the executor-axis identity in `binding.backend_ref`;
    /// this variant owns only the transport-auth realization facts. An absent
    /// credential is valid only when publication proved that the discovered
    /// Agent Card permits anonymous access.
    Remote {
        /// Opaque ownership coordinate for the pinned credential.
        scope_id: awaken_agent_contract::ScopeId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential: Option<Box<awaken_agent_contract::credential::CredentialAccess>>,
        /// Fingerprint of the Agent Card security declaration accepted at
        /// publication. Launch-time discovery must match it before dialing.
        security_fingerprint: String,
    },
}

impl ModelProvisioning {
    fn is_host_executor(&self) -> bool {
        matches!(self, Self::HostExecutor)
    }
}

/// One complete, immutable model candidate in an executable publication.
///
/// `binding` is the small runtime identity copied into [`crate::ChatRequest`].
/// `provisioning` is consumed before the runtime loop to create an executor and
/// therefore never needs to enter each model request.
///
/// ```compile_fail
/// use awaken_runtime_contract::resolved::{ModelBinding, ResolvedModelCandidate};
/// let mut candidate = ResolvedModelCandidate::host(ModelBinding::new("p", "m", "native"));
/// candidate.binding.backend_ref = "acp:codex".into();
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ResolvedModelCandidate {
    #[serde(flatten)]
    binding: ModelBinding,
    #[serde(default, skip_serializing_if = "ModelProvisioning::is_host_executor")]
    provisioning: ModelProvisioning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidResolvedModelCandidate(&'static str);

impl std::fmt::Display for InvalidResolvedModelCandidate {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.0)
    }
}

impl std::error::Error for InvalidResolvedModelCandidate {}

#[derive(Deserialize)]
struct ResolvedModelCandidateWire {
    #[serde(flatten)]
    binding: ModelBinding,
    #[serde(default)]
    provisioning: ModelProvisioning,
}

impl<'de> Deserialize<'de> for ResolvedModelCandidate {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut value = serde_json::Value::deserialize(deserializer)?;
        if let Some(provisioning) = value
            .get_mut("provisioning")
            .and_then(serde_json::Value::as_object_mut)
            && provisioning.get("type").and_then(serde_json::Value::as_str) == Some("provider")
            && !provisioning.contains_key("access_kind")
        {
            if provisioning
                .get("credential")
                .is_some_and(|credential| !credential.is_null())
            {
                // Publications written before the explicit access-source axis
                // could only prove direct access by freezing this credential.
                // Keep that immutable fingerprint shape readable without
                // inferring an uncredentialed route as direct or brokered.
                provisioning.insert("access_kind".into(), serde_json::json!("direct"));
            } else {
                return Err(serde::de::Error::custom(
                    "legacy provider provisioning without access_kind requires an exact credential",
                ));
            }
        }
        let wire =
            ResolvedModelCandidateWire::deserialize(value).map_err(serde::de::Error::custom)?;
        Self::try_from_parts(wire.binding, wire.provisioning).map_err(serde::de::Error::custom)
    }
}

impl ResolvedModelCandidate {
    #[must_use]
    pub fn host(binding: ModelBinding) -> Self {
        Self {
            binding,
            provisioning: ModelProvisioning::HostExecutor,
        }
    }

    pub fn try_backend_owned(
        binding: ModelBinding,
        credential: awaken_agent_contract::credential::CredentialRef,
        model_selection: BackendModelSelection,
        capability_adapter_version: impl Into<String>,
        capability_fingerprint: impl Into<String>,
        session_configuration: AcpSessionConfiguration,
    ) -> Result<Self, InvalidResolvedModelCandidate> {
        Self::try_from_parts(
            binding,
            ModelProvisioning::BackendOwned {
                credential,
                model_selection,
                acp: AcpExecutionProfile {
                    supports_tool_aliases: false,
                    capability_adapter_version: capability_adapter_version.into(),
                    capability_fingerprint: capability_fingerprint.into(),
                    session_configuration,
                },
            },
        )
    }

    /// Build one publication-pinned A2A transport demand.
    pub fn try_remote(
        binding: ModelBinding,
        scope_id: impl Into<awaken_agent_contract::ScopeId>,
        credential: Option<awaken_agent_contract::credential::CredentialAccess>,
        security_fingerprint: impl Into<String>,
    ) -> Result<Self, InvalidResolvedModelCandidate> {
        Self::try_from_parts(
            binding,
            ModelProvisioning::Remote {
                scope_id: scope_id.into(),
                credential: credential.map(Box::new),
                security_fingerprint: security_fingerprint.into(),
            },
        )
    }

    pub fn try_from_parts(
        binding: ModelBinding,
        provisioning: ModelProvisioning,
    ) -> Result<Self, InvalidResolvedModelCandidate> {
        fn canonical_nonempty(value: &str) -> bool {
            !value.is_empty() && value.trim() == value
        }

        let backend = binding.backend();
        match &provisioning {
            ModelProvisioning::HostExecutor => {}
            ModelProvisioning::BackendOwned {
                credential,
                model_selection,
                acp,
            } => {
                if !matches!(backend, Backend::Acp(_)) {
                    return Err(InvalidResolvedModelCandidate(
                        "backend-owned provisioning requires an exact ACP backend",
                    ));
                }
                if !canonical_nonempty(binding.identity().0) || !canonical_nonempty(&credential.id)
                {
                    return Err(InvalidResolvedModelCandidate(
                        "backend-owned provisioning requires exact identity and credential references",
                    ));
                }
                let coherent_model = match model_selection {
                    BackendModelSelection::Default => binding.identity().1.is_empty(),
                    BackendModelSelection::Exact => {
                        ExactModelRef::parse(binding.identity().1.to_owned()).is_ok()
                    }
                };
                if !coherent_model {
                    return Err(InvalidResolvedModelCandidate(
                        "backend model selection and model reference are incoherent",
                    ));
                }
                if !canonical_nonempty(&acp.capability_adapter_version)
                    || !canonical_nonempty(&acp.capability_fingerprint)
                {
                    return Err(InvalidResolvedModelCandidate(
                        "ACP provisioning requires an exact capability pin",
                    ));
                }
            }
            ModelProvisioning::Provider {
                provider_ref,
                route_ref,
                access_kind,
                credential,
                endpoint,
                acp,
                ..
            } => {
                if !canonical_nonempty(binding.identity().0)
                    || !canonical_nonempty(binding.identity().1)
                    || !canonical_nonempty(provider_ref)
                    || !canonical_nonempty(route_ref)
                    || !canonical_nonempty(&endpoint.adapter_kind)
                    || !canonical_nonempty(&endpoint.api_dialect)
                    || !canonical_nonempty(&endpoint.base_url)
                    || !canonical_nonempty(&endpoint.upstream_model)
                {
                    return Err(InvalidResolvedModelCandidate(
                        "provider provisioning requires complete canonical route coordinates",
                    ));
                }
                let backend_matches = matches!(
                    (&backend, acp),
                    (Backend::Native, None) | (Backend::Acp(_), Some(_))
                );
                if !backend_matches {
                    return Err(InvalidResolvedModelCandidate(
                        "provider provisioning and executor backend are incoherent",
                    ));
                }
                if let Some(acp) = acp
                    && (!canonical_nonempty(&acp.capability_adapter_version)
                        || !canonical_nonempty(&acp.capability_fingerprint))
                {
                    return Err(InvalidResolvedModelCandidate(
                        "ACP provider provisioning requires an exact capability pin",
                    ));
                }
                if *access_kind == ProviderAccessKind::Brokered && credential.is_some() {
                    return Err(InvalidResolvedModelCandidate(
                        "brokered provider provisioning cannot carry a Workspace credential",
                    ));
                }
            }
            ModelProvisioning::Remote {
                security_fingerprint,
                ..
            } => {
                if !matches!(backend, Backend::Remote(_)) || !binding.identity().1.is_empty() {
                    return Err(InvalidResolvedModelCandidate(
                        "remote provisioning requires an exact A2A backend and no local model",
                    ));
                }
                if !canonical_nonempty(security_fingerprint) {
                    return Err(InvalidResolvedModelCandidate(
                        "remote provisioning requires an exact security fingerprint",
                    ));
                }
            }
        }
        Ok(Self {
            binding,
            provisioning,
        })
    }

    #[must_use]
    pub fn binding(&self) -> &ModelBinding {
        &self.binding
    }

    #[must_use]
    pub fn with_acp_tool_alias_support(mut self, supported: bool) -> Self {
        match &mut self.provisioning {
            ModelProvisioning::BackendOwned { acp, .. } => acp.supports_tool_aliases = supported,
            ModelProvisioning::Provider { acp: Some(acp), .. } => {
                acp.supports_tool_aliases = supported
            }
            _ => {}
        }
        self
    }

    #[must_use]
    pub fn provisioning(&self) -> &ModelProvisioning {
        &self.provisioning
    }
}

impl std::ops::Deref for ResolvedModelCandidate {
    type Target = ModelBinding;

    fn deref(&self) -> &Self::Target {
        &self.binding
    }
}

impl AsRef<ModelBinding> for ResolvedModelCandidate {
    fn as_ref(&self) -> &ModelBinding {
        &self.binding
    }
}

/// A normalized model-visible tool input schema. Construction and deserialization
/// share one validation boundary, so an invalid root shape cannot enter a
/// [`ToolDescriptor`] and provider adapters need no defensive normalization.
///
/// ```compile_fail
/// use awaken_runtime_contract::resolved::ToolSchema;
///
/// let _ = ToolSchema(serde_json::json!({"type": "string"}));
/// ```
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(transparent)]
pub struct ToolSchema(serde_json::Value);

impl<'de> Deserialize<'de> for ToolSchema {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = serde_json::Value::deserialize(deserializer)?;
        normalize_model_tool_schema(value)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

impl std::ops::Deref for ToolSchema {
    type Target = serde_json::Value;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Model-visible tool identity pinned in the resolved spec. The runtime projects
/// `id`/`description`/`parameters` into the inference request. Content identity
/// is derived from the current complete state, never stored as a second mutable
/// fact. It carries no executable handle — authority lives behind the gate and
/// `ToolExecutor`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolDescriptor {
    content_namespace: String,
    pub id: String,
    /// Natural-language description shown to the model.
    pub description: String,
    /// JSON Schema for the tool arguments. The executing side validates calls
    /// against this; an empty object means "no declared parameters".
    pub parameters: ToolSchema,
    /// Strong semantic role used by configuration compilation. The compiler can
    /// select a delegation capability without naming a concrete builtin tool id.
    #[serde(default, skip_serializing_if = "ToolKind::is_regular")]
    pub kind: ToolKind,
    /// Canonical tools reachable only through this descriptor's detached
    /// launcher surface. The relation is a derived catalog projection (not a
    /// second registry): request presentation hides the targets and specializes
    /// this launcher's schema from their authoritative descriptors.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub detached_targets: BTreeSet<String>,
    /// Execution-only recovery policy. It is never projected into the model's
    /// tool schema; the runtime validates it against the executable tool's
    /// trusted capability before any recovery action.
    #[serde(default, skip_serializing_if = "is_default_tool_recovery")]
    pub recovery_policy: awaken_tool_contract::tool::ToolRecoveryPolicy,
    /// Optional provider-native realization of this same builtin capability.
    /// The canonical tool id remains the Agent-facing identity; an exact
    /// provider adapter may project it to this server-tool wire instead of a
    /// function. Absence always means ordinary host execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_server_tool: Option<ProviderServerTool>,
    /// Neutral trust boundary for this tool's returned results. Tools that
    /// ingest untrusted external content (such as public web pages) declare
    /// [`ToolResultTrust::UntrustedExternal`] so the runtime projects their
    /// results inside `<untrusted_external_data>` without hardcoding tool ids.
    #[serde(default, skip_serializing_if = "ToolResultTrust::is_default")]
    pub result_trust: ToolResultTrust,
}

/// Neutral trust classification of a tool's output at the model request view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolResultTrust {
    #[default]
    Default,
    UntrustedExternal,
}

impl ToolResultTrust {
    const fn is_default(&self) -> bool {
        matches!(self, Self::Default)
    }
}

/// Exact provider-native server-tool projection selected during publication.
///
/// This is deliberately a closed capability rather than three free strings and
/// an arbitrary JSON object. Adding another provider-owned tool therefore
/// requires an explicit domain variant and an adapter projection; a compatible
/// endpoint can never acquire provider execution merely by choosing a spelling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProviderServerTool {
    OpenAiWebSearch,
    OpenAiWebSearchConfigured {
        #[serde(default, skip_serializing_if = "OpenAiWebSearchParameters::is_empty")]
        parameters: Box<OpenAiWebSearchParameters>,
    },
    DeepSeekResponsesWebSearch,
    AnthropicWebSearch,
    DeepSeekAnthropicWebSearch,
    GeminiWebSearch,
    VertexWebSearch,
    OpenRouterToolSearch {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_results: Option<ToolSearchLimit>,
    },
    OpenRouterWebSearch {
        #[serde(
            default,
            skip_serializing_if = "OpenRouterWebSearchParameters::is_empty"
        )]
        parameters: OpenRouterWebSearchParameters,
    },
    OpenRouterWebFetch {
        #[serde(
            default,
            skip_serializing_if = "OpenRouterWebFetchParameters::is_empty"
        )]
        parameters: OpenRouterWebFetchParameters,
    },
}

impl ProviderServerTool {
    #[must_use]
    pub const fn openai_web_search() -> Self {
        Self::OpenAiWebSearch
    }

    /// Construct an OpenAI Responses native web search tool with typed policy
    /// and customization parameters, collapsing to [`Self::OpenAiWebSearch`]
    /// when all optional fields are empty.
    #[must_use]
    pub fn openai_web_search_with(parameters: OpenAiWebSearchParameters) -> Self {
        if parameters.is_empty() {
            Self::OpenAiWebSearch
        } else {
            Self::OpenAiWebSearchConfigured {
                parameters: Box::new(parameters),
            }
        }
    }

    #[must_use]
    pub const fn deepseek_responses_web_search() -> Self {
        Self::DeepSeekResponsesWebSearch
    }

    #[must_use]
    pub const fn anthropic_web_search() -> Self {
        Self::AnthropicWebSearch
    }

    #[must_use]
    pub const fn deepseek_anthropic_web_search() -> Self {
        Self::DeepSeekAnthropicWebSearch
    }

    #[must_use]
    pub const fn gemini_web_search() -> Self {
        Self::GeminiWebSearch
    }

    #[must_use]
    pub const fn vertex_web_search() -> Self {
        Self::VertexWebSearch
    }

    /// OpenRouter's provider-owned regex Tool Search. `None` preserves the
    /// provider default (currently five results).
    #[must_use]
    pub const fn openrouter_tool_search(max_results: Option<ToolSearchLimit>) -> Self {
        Self::OpenRouterToolSearch { max_results }
    }

    #[must_use]
    pub const fn openrouter_web_search(parameters: OpenRouterWebSearchParameters) -> Self {
        Self::OpenRouterWebSearch { parameters }
    }

    #[must_use]
    pub const fn openrouter_web_fetch(parameters: OpenRouterWebFetchParameters) -> Self {
        Self::OpenRouterWebFetch { parameters }
    }

    #[must_use]
    pub const fn provider_kind(&self) -> &'static str {
        match self {
            Self::OpenAiWebSearch | Self::OpenAiWebSearchConfigured { .. } => "openai",
            Self::DeepSeekResponsesWebSearch | Self::DeepSeekAnthropicWebSearch => "deepseek",
            Self::AnthropicWebSearch => "anthropic",
            Self::GeminiWebSearch => "gemini",
            Self::VertexWebSearch => "vertex",
            Self::OpenRouterToolSearch { .. }
            | Self::OpenRouterWebSearch { .. }
            | Self::OpenRouterWebFetch { .. } => "openrouter",
        }
    }
}

/// Approximate user location lowered into provider-native search tools.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderWebSearchUserLocation {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub city: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timezone: Option<String>,
}

impl ProviderWebSearchUserLocation {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.country.is_none()
            && self.city.is_none()
            && self.region.is_none()
            && self.timezone.is_none()
    }
}

/// Strongly typed OpenAI Responses native Web Search configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenAiWebSearchParameters {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_context_size: Option<OpenRouterSearchContextSize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_web_access: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_location: Option<ProviderWebSearchUserLocation>,
}

impl OpenAiWebSearchParameters {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.allowed_domains.is_empty()
            && self.search_context_size.is_none()
            && self.external_web_access.is_none()
            && self
                .user_location
                .as_ref()
                .is_none_or(ProviderWebSearchUserLocation::is_empty)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterSearchEngine {
    Auto,
    Native,
    Exa,
    Firecrawl,
    Parallel,
    Perplexity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterFetchEngine {
    Auto,
    Native,
    Exa,
    Openrouter,
    Firecrawl,
    Parallel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenRouterSearchContextSize {
    Low,
    Medium,
    High,
}

/// Strongly typed OpenRouter Web Search configuration. Unknown extension keys
/// fail at publication rather than crossing the domain as arbitrary JSON.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRouterWebSearchParameters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<OpenRouterSearchEngine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_results: Option<std::num::NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_total_results: Option<std::num::NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search_context_size: Option<OpenRouterSearchContextSize>,
}

impl OpenRouterWebSearchParameters {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Strongly typed OpenRouter Web Fetch configuration.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenRouterWebFetchParameters {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<OpenRouterFetchEngine>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<std::num::NonZeroU32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_content_tokens: Option<std::num::NonZeroU32>,
}

impl OpenRouterWebFetchParameters {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

#[derive(Deserialize)]
struct ToolDescriptorWire {
    #[serde(default)]
    content_namespace: Option<String>,
    #[serde(default)]
    content_hash: Option<String>,
    id: String,
    description: String,
    parameters: ToolSchema,
    #[serde(default)]
    kind: ToolKind,
    #[serde(default)]
    detached_targets: BTreeSet<String>,
    #[serde(default)]
    recovery_policy: awaken_tool_contract::tool::ToolRecoveryPolicy,
    #[serde(default)]
    provider_server_tool: Option<ProviderServerTool>,
    #[serde(default)]
    result_trust: ToolResultTrust,
}

impl<'de> Deserialize<'de> for ToolDescriptor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let wire = ToolDescriptorWire::deserialize(deserializer)?;
        let content_namespace = match wire.content_namespace {
            Some(namespace) => namespace,
            None => legacy_tool_content_namespace(
                wire.content_hash.as_deref().unwrap_or_default(),
                &wire.id,
            )
            .ok_or_else(|| serde::de::Error::missing_field("content_namespace"))?,
        };
        Ok(Self {
            content_namespace,
            id: wire.id,
            description: wire.description,
            parameters: wire.parameters,
            kind: wire.kind,
            detached_targets: wire.detached_targets,
            recovery_policy: wire.recovery_policy,
            provider_server_tool: wire.provider_server_tool,
            result_trust: wire.result_trust,
        })
    }
}

fn legacy_tool_content_namespace(content_hash: &str, id: &str) -> Option<String> {
    let marker = format!(":{id}:");
    content_hash.match_indices(&marker).find_map(|(index, _)| {
        let identity = &content_hash[index + marker.len()..];
        let digest = identity.get(..16)?;
        let semantic_tail = identity.get(16..)?;
        (digest.bytes().all(|byte| byte.is_ascii_hexdigit())
            && (semantic_tail.is_empty()
                || semantic_tail.starts_with(":kind:")
                || semantic_tail.starts_with(":recovery:")))
        .then(|| content_hash[..index].to_owned())
    })
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    #[default]
    Regular,
    /// Executable only through the Runtime's detached/background orchestration
    /// path. It remains in the canonical executable catalog so the wrapper can
    /// resolve the exact descriptor and executor, but is never projected to the
    /// model and a forged direct model call must fail closed.
    DetachedOnly,
    /// Declared by a protocol client. The runtime advertises it to the model but
    /// never invokes a host executor; it awaits an exact externally supplied
    /// result through the normal durable resume ticket.
    ClientExecuted,
    AgentDelegation,
    /// Model-facing consultation capability executed through the runtime's
    /// durable [`RunDelegationService`](crate::delegation::RunDelegationService)
    /// against the publication-pinned advisor candidate, never a host `RawTool`
    /// or a second inline model path.
    Advisor,
}

impl ToolKind {
    const fn is_regular(&self) -> bool {
        matches!(self, Self::Regular)
    }
}

fn is_default_tool_recovery(policy: &awaken_tool_contract::tool::ToolRecoveryPolicy) -> bool {
    policy == &awaken_tool_contract::tool::ToolRecoveryPolicy::default()
}

impl ToolDescriptor {
    /// Generate the descriptor of a compiled typed tool. `Tool::Args` is the
    /// only input-schema authority: callers provide neither JSON nor a repeated
    /// id/description, so the executable and advertised contracts cannot drift.
    pub fn for_tool<T: awaken_tool_contract::tool::Tool>(prefix: &str) -> Self {
        Self::try_for_tool::<T>(prefix)
            .expect("trusted typed tool arguments must carry a valid object parameter schema")
    }

    /// Fallible typed constructor for application-defined tools.
    pub fn try_for_tool<T: awaken_tool_contract::tool::Tool>(
        prefix: &str,
    ) -> Result<Self, ToolSchemaError> {
        let parameters = model_tool_schema::<T::Args>();
        Self::try_pinned(prefix, T::ID, T::DESCRIPTION, parameters)
    }

    /// Generate a descriptor for a typed model-visible capability that is not
    /// executed as a [`Tool`](awaken_tool_contract::tool::Tool), such as Agent delegation.
    /// The capability still cannot supply a hand-written parameter schema.
    pub fn for_args<A: schemars::JsonSchema>(
        prefix: &str,
        id: impl Into<String>,
        description: impl Into<String>,
    ) -> Self {
        let parameters = model_tool_schema::<A>();
        Self::pinned(prefix, id, description, parameters)
    }

    /// Build a descriptor whose content identity is derived from its complete
    /// current state. `prefix` namespaces the owner (e.g. `builtin:hand`).
    pub fn pinned(
        prefix: &str,
        id: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self::try_pinned(prefix, id, description, parameters)
            .expect("trusted tool descriptors must carry a valid object parameter schema")
    }

    /// Fallible constructor for descriptors originating outside the trusted
    /// process, such as MCP or protocol clients. It shares the exact canonical
    /// schema and content-hash path with [`Self::pinned`].
    pub fn try_pinned(
        prefix: &str,
        id: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Result<Self, ToolSchemaError> {
        let parameters = ToolSchema(normalize_model_tool_schema(parameters)?);
        let id = id.into();
        let description = description.into();
        Ok(Self {
            content_namespace: prefix.to_string(),
            id,
            description,
            parameters,
            kind: ToolKind::Regular,
            detached_targets: BTreeSet::new(),
            recovery_policy: awaken_tool_contract::tool::ToolRecoveryPolicy::default(),
            provider_server_tool: None,
            result_trust: ToolResultTrust::Default,
        })
    }

    /// Return the one provider-compatible projection. The schema was already
    /// normalized at construction or deserialization, so adapters cannot forget
    /// a validation step.
    pub fn model_parameters(&self) -> serde_json::Value {
        self.parameters.0.clone()
    }

    /// Owner namespace frozen with the descriptor. A display name alone does
    /// not identify the source or execution owner of a tool result.
    #[must_use]
    pub fn content_namespace(&self) -> &str {
        &self.content_namespace
    }

    /// Stable content identity derived from every descriptor fact that changes
    /// model projection or execution semantics.
    #[must_use]
    pub fn content_hash(&self) -> String {
        content_hash(
            &self.content_namespace,
            &self.id,
            &self.description,
            &self.parameters,
            self.kind,
            &self.detached_targets,
            &self.recovery_policy,
            self.provider_server_tool.as_ref(),
            self.result_trust,
        )
    }

    /// Build a tool whose result is owned by the calling protocol client. This
    /// is the single constructor for that execution ownership; adapters must not
    /// recreate its namespace/kind convention independently.
    pub fn client_executed(
        id: impl Into<String>,
        description: impl Into<String>,
        parameters: serde_json::Value,
    ) -> Self {
        Self::pinned("client-executed", id, description, parameters)
            .with_kind(ToolKind::ClientExecuted)
    }

    /// Mark the descriptor as the one Agent-delegation capability. The role is
    /// part of its content identity even though it is not model-visible.
    #[must_use]
    pub fn with_kind(mut self, kind: ToolKind) -> Self {
        self.kind = kind;
        self
    }

    /// Bind this launcher to the exact canonical tools selected by its owning
    /// configuration. The complete model schema is derived later from the one
    /// executable catalog, after static and dynamic tools converge.
    #[must_use]
    pub fn with_detached_targets(mut self, targets: impl IntoIterator<Item = String>) -> Self {
        self.detached_targets = targets.into_iter().collect();
        self
    }

    /// Pin an execution recovery policy without changing the model-visible
    /// schema. The policy still enters the content address so changing recovery
    /// semantics produces a different resolved snapshot.
    #[must_use]
    pub fn with_recovery(
        mut self,
        recovery: awaken_tool_contract::tool::ToolRecoveryPolicy,
    ) -> Self {
        self.recovery_policy = recovery;
        self
    }

    /// Bind this canonical builtin to one exact provider-server realization.
    #[must_use]
    pub fn with_provider_server_tool(mut self, projection: ProviderServerTool) -> Self {
        self.provider_server_tool = Some(projection);
        self
    }

    /// Declare the trust boundary of results returned by this tool.
    #[must_use]
    pub fn with_result_trust(mut self, trust: ToolResultTrust) -> Self {
        self.result_trust = trust;
        self
    }
}

/// Generate the conservative JSON Schema dialect shared by model-provider tool
/// APIs. Definitions are inlined and the meta-schema/type-name annotations are
/// omitted: they do not describe model input, can make an internal Rust rename
/// alter a content hash, and are rejected by some compatible endpoints.
fn model_tool_schema<A: schemars::JsonSchema>() -> serde_json::Value {
    let settings = schemars::generate::SchemaSettings::draft07().with(|settings| {
        settings.meta_schema = None;
        settings.inline_subschemas = true;
    });
    let mut schema = serde_json::to_value(settings.into_generator().into_root_schema_for::<A>())
        .expect("a derived JSON Schema must serialize");
    if let Some(object) = schema.as_object_mut() {
        object.remove("title");
    }
    schema
}

/// Why a model-visible tool parameter schema cannot be projected safely.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("invalid model tool schema at {path}: {reason}")]
pub struct ToolSchemaError {
    path: String,
    reason: String,
}

impl ToolSchemaError {
    fn new(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            reason: reason.into(),
        }
    }
}

/// Canonicalize one model-visible JSON Schema before hashing or provider
/// projection. Tool arguments are always an object. Missing object
/// `properties` and array `items` are compatibility-equivalent omissions and
/// receive explicit empty values; contradictory types fail closed.
pub fn normalize_model_tool_schema(
    mut schema: serde_json::Value,
) -> Result<serde_json::Value, ToolSchemaError> {
    let root = schema
        .as_object_mut()
        .ok_or_else(|| ToolSchemaError::new("$", "root must be a JSON object"))?;
    match root.get("type") {
        None => {
            root.insert("type".into(), serde_json::Value::String("object".into()));
        }
        Some(serde_json::Value::String(kind)) if kind == "object" => {}
        Some(_) => {
            return Err(ToolSchemaError::new(
                "$.type",
                "tool arguments must have type `object`",
            ));
        }
    }
    if let Err(mut err) = normalize_model_tool_schema_node(&mut schema) {
        err.path = format!("${}", err.path);
        return Err(err);
    }
    Ok(schema)
}

fn normalize_model_tool_schema_node(schema: &mut serde_json::Value) -> Result<(), ToolSchemaError> {
    let Some(object) = schema.as_object_mut() else {
        return Ok(());
    };
    match object.get("type").and_then(serde_json::Value::as_str) {
        Some("object") => match object.get("properties") {
            None => {
                object.insert(
                    "properties".into(),
                    serde_json::Value::Object(serde_json::Map::new()),
                );
            }
            Some(serde_json::Value::Object(_)) => {}
            Some(_) => {
                return Err(ToolSchemaError::new(
                    ".properties",
                    "`properties` must be a JSON object",
                ));
            }
        },
        Some("array") if !object.contains_key("items") => {
            object.insert(
                "items".into(),
                serde_json::Value::Object(serde_json::Map::new()),
            );
        }
        _ => {}
    }

    // Simplify optional nullable union types (`["array", "null"]` -> `"array"`)
    // on object properties not listed in `required`. OpenAI-compatible gateways
    // and several MoE tool-call templates only recognize scalar `"type"` strings
    // and fall back to emitting stringified arrays/integers when given type arrays.
    // Required nullable fields preserve their explicit union.
    let required_keys: std::collections::BTreeSet<String> = object
        .get("required")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(serde_json::Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if let Some(entries) = object
        .get_mut("properties")
        .and_then(serde_json::Value::as_object_mut)
    {
        for (key, value) in entries.iter_mut() {
            if required_keys.contains(key) {
                continue;
            }
            if let Some(prop) = value.as_object_mut()
                && let Some(single_kind) = prop.get("type").and_then(single_non_null_union_type)
            {
                prop.insert("type".into(), serde_json::Value::String(single_kind));
            }
        }
    }

    // Collapse homogeneous draft-07 tuple `items: [S, S, ...]` (generated by
    // schemars for fixed-size Rust arrays such as `[i64; 2]`) into standard
    // single-schema `items: S` with `minItems`/`maxItems` preserved. Many
    // provider gateways reject or mis-render tuple-form `items` arrays.
    let is_array_node = match object.get("type") {
        Some(serde_json::Value::String(kind)) => kind == "array",
        Some(serde_json::Value::Array(kinds)) => {
            kinds.iter().any(|kind| kind.as_str() == Some("array"))
        }
        _ => false,
    };
    if is_array_node
        && let Some(tuple_items) = object.get("items").and_then(serde_json::Value::as_array)
        && !tuple_items.is_empty()
        && tuple_items.iter().all(|item| item == &tuple_items[0])
    {
        let tuple_len = tuple_items.len() as u64;
        let uniform = tuple_items[0].clone();
        object.insert("items".into(), uniform);
        object
            .entry("minItems".to_owned())
            .or_insert_with(|| serde_json::Value::from(tuple_len));
        object
            .entry("maxItems".to_owned())
            .or_insert_with(|| serde_json::Value::from(tuple_len));
    }

    // Traverse only JSON Schema subschema keywords in one pass over the
    // object's actual keys (avoiding 18 per-node hash lookups and hot-path
    // error-path String allocations). Values under `default`, `const`, `enum`,
    // `examples`, and extension metadata are instance data, even when an
    // object in that data happens to contain a `type` field.
    for (keyword, value) in object.iter_mut() {
        match keyword.as_str() {
            "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas" => {
                if let Some(entries) = value.as_object_mut() {
                    for (key, entry) in entries {
                        if let Err(mut err) = normalize_model_tool_schema_node(entry) {
                            err.path = format!(".{keyword}.{key}{}", err.path);
                            return Err(err);
                        }
                    }
                }
            }
            "items"
            | "contains"
            | "additionalProperties"
            | "unevaluatedProperties"
            | "propertyNames"
            | "not"
            | "if"
            | "then"
            | "else" => {
                if let Err(mut err) = normalize_model_tool_schema_node(value) {
                    err.path = format!(".{keyword}{}", err.path);
                    return Err(err);
                }
            }
            "allOf" | "anyOf" | "oneOf" | "prefixItems" => {
                if let Some(items) = value.as_array_mut() {
                    for (index, item) in items.iter_mut().enumerate() {
                        if let Err(mut err) = normalize_model_tool_schema_node(item) {
                            err.path = format!(".{keyword}[{index}]{}", err.path);
                            return Err(err);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn single_non_null_union_type(value: &serde_json::Value) -> Option<String> {
    let kinds = value.as_array()?;
    if kinds.len() != 2 {
        return None;
    }
    let mut non_null: Option<&str> = None;
    let mut has_null = false;
    for kind in kinds {
        match kind.as_str()? {
            "null" => has_null = true,
            other => non_null = Some(other),
        }
    }
    if has_null {
        non_null.map(str::to_owned)
    } else {
        None
    }
}

/// Reserved model-facing id of deferred-tool discovery (ADR-0053). The snake-case
/// spelling follows the ordinary client-tool style used by Anthropic, OpenRouter,
/// OpenAI-compatible, and Gemini-compatible APIs. The compiler prevents an author
/// from shadowing it with a catalog id or alias.
pub const TOOL_SEARCH_ID: &str = "tool_search";

/// Default number of definitions returned by one client-side discovery call. It is
/// deliberately small: discovery should expose the few tools needed for the next
/// step, not recreate the full catalog in the transcript.
pub const DEFAULT_TOOL_SEARCH_RESULTS: usize = 5;

/// Reserved model-facing name of the advisor service tool.
pub const ADVISOR_TOOL_ID: &str = "advisor";
/// Model-visible notice used when the configured Advisor capability is absent.
/// Runtime and Host share this value so fresh and recovered calls cannot expose
/// different failure text.
pub const ADVISOR_UNAVAILABLE_NOTICE: &str = "Advisor consultation unavailable.";
/// Model-visible notice for a terminal Advisor child failure or targeted
/// interruption. The underlying child failure remains in its own Run lifecycle;
/// only this generic text crosses back into the primary model transcript.
pub const ADVISOR_FAILURE_NOTICE: &str = "Advisor consultation failed.";

/// How deferred-tool guidance is added to the model request. This affects only the
/// request view; it is never committed into the Thread transcript.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ToolPromptInjection {
    /// Inject the runtime-owned provider-neutral discovery guidance.
    #[default]
    Automatic,
    /// Publish `tool_search`, but do not inject an additional system message.
    Disabled,
    /// Inject composition-owned guidance instead of the default wording.
    Custom { text: String },
}

/// Tool-discovery behavior compiled into an executable Agent revision. An absent
/// `max_results` means [`DEFAULT_TOOL_SEARCH_RESULTS`]; the constrained value
/// prevents zero and oversized limits from entering a resolved snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDiscoverySettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_results: Option<awaken_tool_contract::tool_discovery::ToolSearchLimit>,
    #[serde(default, skip_serializing_if = "ToolPromptInjection::is_automatic")]
    pub prompt: ToolPromptInjection,
}

impl ToolPromptInjection {
    #[must_use]
    pub const fn is_automatic(&self) -> bool {
        matches!(self, Self::Automatic)
    }
}

impl ToolDiscoverySettings {
    #[must_use]
    pub fn effective_max_results(&self) -> usize {
        self.max_results
            .map_or(DEFAULT_TOOL_SEARCH_RESULTS, |limit| {
                usize::from(limit.get())
            })
    }
}

/// Build the reserved client-side `tool_search` descriptor for deferred tool
/// discovery. Only names or namespace summaries are listed in the immutable
/// system prompt; full schemas are returned by the search result and appended
/// on the following step.
fn tool_search_descriptor(settings: &ToolDiscoverySettings) -> ToolDescriptor {
    let mut parameters =
        model_tool_schema::<awaken_tool_contract::tool_discovery::ToolSearchInput>();
    if let Some(maximum) = parameters.pointer_mut("/properties/max_results/maximum") {
        debug_assert_eq!(
            maximum.as_u64(),
            Some(u64::from(
                awaken_tool_contract::tool_discovery::ToolSearchLimit::MAX
            ))
        );
    }
    parameters["properties"]["max_results"]["maximum"] =
        serde_json::json!(settings.effective_max_results());
    ToolDescriptor::pinned(
        "builtin:presentation",
        TOOL_SEARCH_ID,
        "Search deferred tools whose definitions are loaded on demand. Search by capability keywords, tool name, or argument purpose; use `select:name_a,name_b` for exact names or `regex:^prefix` for pattern matching. Call `tool_search` BEFORE concluding that an external/MCP or specialized capability is unavailable—never call or invent an unloaded tool name before discovering it here. If a search returns no matches or permission is denied, stop searching and report unavailability instead of retrying synonymous queries. Once matching tools are revealed, call them directly on the next step without searching again.",
        parameters,
    )
}

/// Whether one authorized tool definition is sent eagerly or exposed through
/// provider-neutral discovery.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    #[default]
    Eager,
    OnDemand,
}

/// Closed selector vocabulary for static and live tool ids. Exact ids cover one
/// tool; prefixes cover dynamic namespaces such as `mcp__docs__`. Regex/glob text
/// is deliberately excluded so malformed selectors cannot enter a snapshot and
/// the contract need not depend on an extension-owned matcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum ToolSelector {
    Exact(String),
    Prefix(String),
}

impl ToolSelector {
    #[must_use]
    pub fn matches(&self, canonical_id: &str) -> bool {
        match self {
            Self::Exact(id) => canonical_id == id,
            Self::Prefix(prefix) => canonical_id.starts_with(prefix),
        }
    }
}

/// One ordered selector rule over canonical tool ids. Rules are evaluated
/// first-match wins; an exact presentation override has final precedence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExposureRule {
    pub selector: ToolSelector,
    pub exposure: ToolExposure,
}

/// Catalog-wide exposure policy. It contains selectors only, never descriptors,
/// so dynamic MCP tools and static tools remain in one authoritative catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolExposurePolicy {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<ToolExposureRule>,
    #[serde(default, skip_serializing_if = "ToolExposure::is_eager")]
    pub default: ToolExposure,
}

impl ToolExposure {
    #[must_use]
    pub const fn is_eager(&self) -> bool {
        matches!(self, Self::Eager)
    }
}

impl ToolExposurePolicy {
    #[must_use]
    pub fn resolve(&self, canonical_id: &str) -> ToolExposure {
        self.rules
            .iter()
            .find(|rule| rule.selector.matches(canonical_id))
            .map_or(self.default, |rule| rule.exposure)
    }

    #[must_use]
    pub fn is_default(&self) -> bool {
        self.rules.is_empty() && self.default == ToolExposure::Eager
    }
}

/// The model-facing presentation of an agent's tools (ADR-0053): a per-tool `alias`,
/// `description`, and optional exposure override, keyed by the tool's **canonical** id — a
/// catalog id or an MCP `mcp__<server>__<tool>` id — so it applies uniformly to static
/// and MCP tools alike.
///
/// This value object owns the single invariant of tool aliasing: *an alias exists only
/// in the model-facing layer; every internal consumer (permission gate, state machine,
/// dispatch, metrics) sees the canonical id.* It exposes exactly the two directions that
/// invariant needs — [`present`](Self::present) (canonical descriptors → the model face)
/// and [`resolve`](Self::resolve) (a model-supplied id → its canonical id) — so no caller
/// re-implements the mapping. An empty presentation is inert: [`present`](Self::present)
/// returns its input unchanged and [`resolve`](Self::resolve) is the identity, so a
/// config with no overrides compiles to a byte-identical tool face.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolPresentation {
    /// Canonical tool id → its exact presentation override.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    overrides: BTreeMap<String, ToolPresentationOverride>,
    #[serde(default, skip_serializing_if = "ToolExposurePolicy::is_default")]
    exposure: ToolExposurePolicy,
    #[serde(default, skip_serializing_if = "ToolDiscoverySettings::is_default")]
    discovery: ToolDiscoverySettings,
}

/// One exact tool's optional appearance and exposure override.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolPresentationOverride {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<ToolExposure>,
}

/// Appearance/exposure projection before Run-scoped discovery is applied.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresentedToolCatalog {
    pub visible: Vec<ToolDescriptor>,
    pub discoverable: Vec<ToolDescriptor>,
}

/// The one complete model projection for a Step. Tools and request-only guidance
/// are derived from the same presented catalog so visibility cannot drift from
/// the prompt and descriptors are traversed only once per request.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolModelProjection {
    pub tools: Vec<ToolDescriptor>,
    pub prompt: Option<String>,
}

impl ToolDiscoverySettings {
    #[must_use]
    pub fn is_default(&self) -> bool {
        self == &Self::default()
    }
}

/// Stable content hash over the model-visible descriptor surface. Uses a
/// canonical JSON encoding so equal schemas hash equally regardless of the
/// in-memory `Value` shape, and SHA-256 so the digest is portable across
/// processes and Rust versions. Only its source facts are persisted; the hash is
/// always derived, so stale or forged duplicate identity cannot be represented.
#[allow(clippy::too_many_arguments)]
fn content_hash(
    prefix: &str,
    id: &str,
    description: &str,
    parameters: &serde_json::Value,
    kind: ToolKind,
    detached_targets: &BTreeSet<String>,
    recovery: &awaken_tool_contract::tool::ToolRecoveryPolicy,
    provider_server_tool: Option<&ProviderServerTool>,
    result_trust: ToolResultTrust,
) -> String {
    use sha2::{Digest, Sha256};
    let canonical = parameters.to_string();
    let mut hasher = Sha256::new();
    // Length-prefix each field so `(id, description)` and `(id+description, "")`
    // cannot collide by concatenation.
    let kind = match kind {
        ToolKind::Regular => "regular",
        ToolKind::DetachedOnly => "detached_only",
        ToolKind::ClientExecuted => "client_executed",
        ToolKind::AgentDelegation => "agent_delegation",
        ToolKind::Advisor => "advisor",
    };
    let recovery_mode = match recovery.mode() {
        awaken_tool_contract::tool::ToolRecoveryMode::NeverReplay => "never_replay",
        awaken_tool_contract::tool::ToolRecoveryMode::ReplaySafe => "replay_safe",
        awaken_tool_contract::tool::ToolRecoveryMode::Idempotent => "idempotent",
        awaken_tool_contract::tool::ToolRecoveryMode::DurableRequest => "durable_request",
    };
    let server_projection = provider_server_tool
        .map(|projection| serde_json::to_string(projection).expect("provider tool serializes"))
        .unwrap_or_default();
    for field in [
        id,
        description,
        canonical.as_str(),
        kind,
        recovery_mode,
        server_projection.as_str(),
    ] {
        hasher.update((field.len() as u64).to_le_bytes());
        hasher.update(field.as_bytes());
    }
    for target in detached_targets {
        hasher.update((target.len() as u64).to_le_bytes());
        hasher.update(target.as_bytes());
    }
    if result_trust == ToolResultTrust::UntrustedExternal {
        let tag = "trust:untrusted_external";
        hasher.update((tag.len() as u64).to_le_bytes());
        hasher.update(tag.as_bytes());
    }
    hasher.update(recovery.max_attempts().get().to_le_bytes());
    let digest = hasher.finalize();
    let mut short_digest = [0_u8; 8];
    short_digest.copy_from_slice(&digest[..8]);
    // 16 hex chars (64 bits) keeps the id readable while a schema change still
    // moves the digest; the full prefix keeps owner namespacing.
    format!("{prefix}:{id}:{:016x}", u64::from_le_bytes(short_digest))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolvedRun {
    pub snapshot_id: crate::snapshot::ExecutableAgentSnapshotId,
    pub agent_id: crate::snapshot::AgentId,
    pub spec: ResolvedSpec,
}

#[path = "resolved/provider_candidate.rs"]
mod provider_candidate;

#[path = "resolved/tool_presentation.rs"]
mod tool_presentation;

#[cfg(test)]
#[path = "resolved/tests.rs"]
mod tests;

#[cfg(test)]
mod exhaustive {
    use super::*;

    /// @exhaustive bool(2) x bool(2) x bool(2) = 8
    /// @obligation model_advisor.never_substitutes_for_primary_admission_or_duplicates_a_binding
    #[test]
    fn advisor_never_substitutes_for_primary_model_admission() {
        // The de-duplication fact enters through the production derivation over
        // real bindings, not as a free bool: whether the Advisor duplicates a
        // published route is decided by `ModelBinding` equality over admissible
        // bindings, one of which may carry a different provider identity.
        //
        // Causes: whether any candidate is published, whether an Advisor exists,
        // and whether the Advisor's binding is the published one. Effects: R1 no
        // published candidate => never admitted (an Advisor cannot create primary
        // admission); R2 no Advisor => never admitted; R3 an Advisor on an already
        // published binding => never admitted (no second credential/claim slot);
        // R4 otherwise admitted. At most one published candidate; the executable
        // tests in `resolved/tests.rs` cover multi-candidate pools.
        let binding = |distinct: bool| {
            ModelBinding::parse(if distinct { "q" } else { "p" }, "m", "native")
                .expect("the coordinates are admissible")
        };
        let published = binding(false);
        for distinct_advisor in [false, true] {
            let advisor = binding(distinct_advisor);
            for has_candidate in [false, true] {
                for has_advisor in [false, true] {
                    let candidates: &[&ModelBinding] =
                        if has_candidate { &[&published] } else { &[] };
                    let advisor_ref = has_advisor.then_some(&advisor);
                    let advisor_is_duplicate =
                        advisor_binding_is_duplicate(candidates.iter().copied(), advisor_ref);
                    assert_eq!(
                        advisor_is_duplicate,
                        has_advisor && has_candidate && advisor == published,
                        "an Advisor duplicates exactly a published candidate carrying its own binding"
                    );
                    // The first two facts are production's own projections of the
                    // same shapes, not the free bools that chose them.
                    let admitted = advisor_candidate_is_admitted(
                        !candidates.is_empty(),
                        advisor_ref.is_some(),
                        advisor_is_duplicate,
                    );
                    if !has_candidate {
                        assert!(!admitted, "R1 an Advisor never creates primary admission");
                    }
                    if !has_advisor {
                        assert!(!admitted, "R2 no Advisor, no advisory route");
                    }
                    if advisor_is_duplicate {
                        assert!(
                            !admitted,
                            "R3 a duplicate route spends no second claim slot"
                        );
                    }
                    assert_eq!(
                        admitted,
                        has_candidate && has_advisor && !advisor_is_duplicate,
                        "R4 an Advisor on its own route beside a published candidate is admitted"
                    );
                }
            }
        }
    }
}
