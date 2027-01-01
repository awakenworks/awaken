use awaken_agent_contract::agent::operator_input::DurableInput;
use std::collections::BTreeMap;

use super::{
    AcpSpec, Backend, BackendModelSelection, ContextPolicy, InferencePlacementMechanism,
    ModelBinding, ProviderServerTool, ResolvedModelCandidate, ResolvedSpec, ToolDescriptor,
    ToolExposure, ToolExposurePolicy, ToolExposureRule, ToolKind, ToolPresentation,
    ToolPresentationOverride, ToolSelector, content_hash, durable_operator_requirement,
    normalize_model_tool_schema,
};

#[test]
fn placement_mechanism_has_one_stable_boundary_vocabulary() {
    // Cause/effect decision table: each supported mechanism must round-trip
    // through its stable cross-context string (R1/R2); an unknown value must
    // fail instead of selecting a default mechanism (R3).
    for (rule, mechanism, wire) in [
        (
            "R1",
            InferencePlacementMechanism::AnthropicRequestBody,
            "anthropic_request_body",
        ),
        (
            "R2",
            InferencePlacementMechanism::FrozenRegionalRoute,
            "frozen_regional_route",
        ),
    ] {
        assert_eq!(mechanism.as_str(), wire, "{rule}");
        assert_eq!(wire.parse(), Ok(mechanism), "{rule}");
    }
    assert!(
        "caller_selected"
            .parse::<InferencePlacementMechanism>()
            .is_err(),
        "R3"
    );
}

fn td(id: &str) -> ToolDescriptor {
    ToolDescriptor::pinned("t", id, format!("desc of {id}"), serde_json::json!({}))
}

#[test]
fn empty_presentation_is_the_identity() {
    let p = ToolPresentation::default();
    assert!(p.is_empty());
    let tools = vec![td("a"), td("mcp__x__y")];
    let out = p.present(&tools);
    assert_eq!(out.visible, tools, "no overrides ⇒ visible set unchanged");
    assert!(out.discoverable.is_empty());
    assert_eq!(p.resolve("a"), "a", "no alias ⇒ resolve is identity");
}

#[test]
fn present_renames_redescribes_and_defers_by_canonical_id() {
    // Works identically for a static id and an MCP id.
    let p = ToolPresentation::from_overrides([
        (
            "a".to_string(),
            ToolPresentationOverride {
                alias: Some("say".into()),
                description: Some("Speak.".into()),
                exposure: None,
            },
        ),
        (
            "mcp__x__y".to_string(),
            ToolPresentationOverride {
                alias: Some("y".into()),
                description: None,
                exposure: Some(ToolExposure::OnDemand),
            },
        ),
        ("noop".to_string(), ToolPresentationOverride::default()),
    ]);
    assert!(!p.is_empty());
    let out = p.present(&[td("a"), td("mcp__x__y"), td("keep")]);
    // `a` renamed + redescribed and stays in the face; `keep` passes through.
    assert!(
        out.visible
            .iter()
            .any(|d| d.id == "say" && d.description == "Speak.")
    );
    assert!(out.visible.iter().any(|d| d.id == "keep"));
    // The MCP tool is deferred (renamed) — withheld from the face.
    assert!(out.visible.iter().all(|d| d.id != "y"));
    assert!(out.discoverable.iter().any(|d| d.id == "y"));
}

#[test]
fn exposure_rules_use_a_closed_first_match_selector_algebra() {
    // Causal graph / decision table:
    // C1 exact selector matches one canonical id; C2 prefix selector matches a
    // live namespace; C3 two rules match; C4 no rule matches; C5 an exact
    // per-tool override exists. Effects: E1/E2 selected exposure applies; E3 the
    // first rule wins; E4 default applies; E5 exact override has final priority.
    // The selector enum has no raw regex/glob variant, so malformed patterns are
    // unconstructable and the contract has no dependency on a matcher plugin.
    let policy = ToolExposurePolicy {
        rules: vec![
            ToolExposureRule {
                selector: ToolSelector::Exact("mcp__docs__search".into()),
                exposure: ToolExposure::Eager,
            },
            ToolExposureRule {
                selector: ToolSelector::Prefix("mcp__docs__".into()),
                exposure: ToolExposure::OnDemand,
            },
        ],
        default: ToolExposure::Eager,
    };
    let presentation = ToolPresentation::from_overrides([(
        "mcp__docs__write".into(),
        ToolPresentationOverride {
            exposure: Some(ToolExposure::Eager),
            ..Default::default()
        },
    )])
    .with_exposure_policy(policy);

    assert_eq!(
        presentation.exposure("mcp__docs__search"),
        ToolExposure::Eager,
        "C1+C3=>E1+E3"
    );
    assert_eq!(
        presentation.exposure("mcp__docs__read"),
        ToolExposure::OnDemand,
        "C2=>E2"
    );
    assert_eq!(presentation.exposure("bash"), ToolExposure::Eager, "C4=>E4");
    assert_eq!(
        presentation.exposure("mcp__docs__write"),
        ToolExposure::Eager,
        "C2+C5=>E5"
    );
}

#[test]
fn one_projection_keeps_tool_visibility_and_discovery_prompt_consistent() {
    // Causal graph: C1 one descriptor is OnDemand; C2 no matching reveal exists;
    // C3 its canonical fingerprint is revealed. Effects: E1 the first projection
    // contains `[visible..., tool_search]` + immutable guidance without the
    // deferred schema; E2 after reveal, the schema is appended *after*
    // `tool_search` while `[visible..., tool_search]` and the discovery prompt
    // remain byte-identical (zero KV prompt-cache prefix busting).
    use super::TOOL_SEARCH_ID;
    let p = ToolPresentation::from_overrides([(
        "mcp__srv__a".to_string(),
        ToolPresentationOverride {
            alias: Some("create_issue".into()),
            description: None,
            exposure: Some(ToolExposure::OnDemand),
        },
    )]);
    let tools = [td("mcp__srv__a"), td("keep")];

    let closed_projection = p.model_projection(&tools, |_, _| false);
    let ids: Vec<&str> = closed_projection
        .tools
        .iter()
        .map(|d| d.id.as_str())
        .collect();
    assert_eq!(ids, vec!["keep", TOOL_SEARCH_ID], "C1+C2=>E1");
    assert!(closed_projection.prompt.is_some(), "C1+C2=>E1");

    // Revealed (by canonical id): the tool is appended after `tool_search`, and
    // both the leading tool prefix and discovery prompt stay byte-identical.
    let revealed_descriptor = p
        .present(&tools)
        .discoverable
        .into_iter()
        .find(|descriptor| descriptor.id == "create_issue")
        .unwrap();
    let revealed_fingerprint = revealed_descriptor.content_hash();
    let revealed_projection = p.model_projection(&tools, |canonical, fingerprint| {
        canonical == "mcp__srv__a" && fingerprint == revealed_fingerprint
    });
    let ids2: Vec<&str> = revealed_projection
        .tools
        .iter()
        .map(|d| d.id.as_str())
        .collect();
    assert_eq!(
        ids2,
        vec!["keep", TOOL_SEARCH_ID, "create_issue"],
        "C3=>E2 append-stable tool ordering preserves the prefix"
    );
    assert_eq!(
        &revealed_projection.tools[..closed_projection.tools.len()],
        &closed_projection.tools[..],
        "C3=>E2 leading tool descriptors stay byte-identical"
    );
    assert_eq!(
        revealed_projection.prompt, closed_projection.prompt,
        "C3=>E2 discovery system prompt stays immutable across reveals"
    );
}

#[test]
fn model_projection_preserves_prefix_across_incremental_reveals() {
    use super::TOOL_SEARCH_ID;
    let policy = ToolExposurePolicy {
        rules: vec![ToolExposureRule {
            selector: ToolSelector::Prefix(awaken_agent_contract::MCP_TOOL_ID_PREFIX.into()),
            exposure: ToolExposure::OnDemand,
        }],
        default: ToolExposure::Eager,
    };
    let presentation = ToolPresentation::default().with_exposure_policy(policy);
    let descriptors = [
        td("bash"),
        td("read"),
        td("mcp__github__list_issues"),
        td("mcp__github__create_issue"),
        td("mcp__docs__search"),
    ];

    let step0 = presentation.model_projection(&descriptors, |_, _| false);
    let ids0: Vec<&str> = step0.tools.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(ids0, vec!["bash", "read", TOOL_SEARCH_ID]);

    let step1 = presentation.model_projection(&descriptors, |canonical, _| {
        canonical == "mcp__github__create_issue"
    });
    let ids1: Vec<&str> = step1.tools.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(
        ids1,
        vec!["bash", "read", TOOL_SEARCH_ID, "mcp__github__create_issue"]
    );
    assert_eq!(&step1.tools[..3], &step0.tools[..3]);
    assert_eq!(step1.prompt, step0.prompt);

    let step2 = presentation.model_projection(&descriptors, |_, _| true);
    let ids2: Vec<&str> = step2.tools.iter().map(|d| d.id.as_str()).collect();
    assert_eq!(
        ids2,
        vec![
            "bash",
            "read",
            TOOL_SEARCH_ID,
            "mcp__github__list_issues",
            "mcp__github__create_issue",
            "mcp__docs__search",
        ]
    );
    assert_eq!(&step2.tools[..3], &step0.tools[..3]);
    assert_eq!(step2.prompt, step0.prompt);
}

#[test]
fn large_discoverable_catalog_summarizes_by_namespace_prefix() {
    let policy = ToolExposurePolicy {
        rules: Vec::new(),
        default: ToolExposure::OnDemand,
    };
    let presentation = ToolPresentation::default().with_exposure_policy(policy);

    // At the 30-tool boundary, keep the flat name list.
    let mcp_id = |server: &str, tool: &str| {
        awaken_agent_contract::McpToolId::new(server, tool)
            .expect("valid test MCP tool id")
            .as_str()
            .to_owned()
    };
    let at_threshold: Vec<ToolDescriptor> = (0..30)
        .map(|index| td(&mcp_id("github", &format!("tool_{index:02}"))))
        .collect();
    let threshold_prompt = presentation
        .model_projection(&at_threshold, |_, _| false)
        .prompt
        .expect("automatic prompt");
    assert!(threshold_prompt.contains("On-demand tool names:"));
    assert!(threshold_prompt.contains(&mcp_id("github", "tool_00")));
    assert!(threshold_prompt.contains(&mcp_id("github", "tool_29")));

    // Above 30 tools, summarize by namespace prefix (count desc, prefix asc)
    // and stay byte-identical before and after reveals.
    let mut large = Vec::new();
    for index in 0..24 {
        large.push(td(&mcp_id("github", &format!("tool_{index:02}"))));
    }
    for index in 0..12 {
        large.push(td(&mcp_id("docs", &format!("tool_{index:02}"))));
    }
    for index in 0..5 {
        large.push(td(&format!("standalone_{index:02}")));
    }
    let before = presentation.model_projection(&large, |_, _| false);
    let after = presentation.model_projection(&large, |_, _| true);
    assert_eq!(before.prompt, after.prompt);
    let summary = before.prompt.expect("namespace summary prompt");
    assert!(
        summary.contains(
            "On-demand tool catalog (41 tools): mcp__github__ (24 tools), mcp__docs__ (12 tools), + 5 other tools."
        ),
        "unexpected summary: {summary}"
    );
    assert!(
        !summary.contains("mcp__github__tool_00"),
        "large catalog must not flat-list every individual tool name"
    );

    // Large catalog with no shared namespace prefixes stays compact.
    let unnamespaced: Vec<ToolDescriptor> = (0..31)
        .map(|index| td(&format!("custom_tool_{index:02}")))
        .collect();
    let unnamespaced_prompt = presentation
        .model_projection(&unnamespaced, |_, _| false)
        .prompt
        .expect("compact catalog prompt");
    assert!(
        unnamespaced_prompt.contains("On-demand tool catalog: 31 tools."),
        "unexpected unnamespaced prompt: {unnamespaced_prompt}"
    );
}

#[test]
fn automatic_discovery_prompt_stays_byte_identical_across_partial_reveals() {
    // Cause/effect decision table for Prompt-Cache stability:
    // C1: 2 OnDemand tools (`zebra`, `alpha`) passed in arbitrary input order.
    // R1: 0/2 revealed -> `tool_search` present, prompt lists sorted names (`alpha, zebra`).
    // R2: 1/2 revealed (`alpha` revealed, `zebra` still deferred) -> `alpha` schema visible,
    //     `tool_search` present, and `prompt` is BYTE-IDENTICAL to R1 (zero cache busting).
    // R3: 2/2 revealed -> both schemas visible, `tool_search` and `prompt` stay byte-identical
    //     (append-stable KV prompt-cache prefix never busts across reveals).
    // R4: Reversed descriptor slice order -> R1 prompt stays byte-identical.
    use super::TOOL_SEARCH_ID;
    let p = ToolPresentation::from_overrides([
        (
            "zebra".to_string(),
            ToolPresentationOverride {
                exposure: Some(ToolExposure::OnDemand),
                ..Default::default()
            },
        ),
        (
            "alpha".to_string(),
            ToolPresentationOverride {
                exposure: Some(ToolExposure::OnDemand),
                ..Default::default()
            },
        ),
    ]);
    let tools = [td("zebra"), td("alpha"), td("eager")];
    let reversed = [td("eager"), td("alpha"), td("zebra")];

    let r1 = p.model_projection(&tools, |_, _| false);
    let r4 = p.model_projection(&reversed, |_, _| false);
    assert_eq!(r1.prompt, r4.prompt, "R4 order-independent prompt bytes");
    let prompt_r1 = r1.prompt.as_deref().expect("R1 prompt present");
    assert!(
        prompt_r1.contains("On-demand tool names: alpha, zebra."),
        "R1 sorted names: {prompt_r1}"
    );

    let alpha_fp = td("alpha").content_hash();
    let zebra_fp = td("zebra").content_hash();
    let r2 = p.model_projection(&tools, |canonical, fp| {
        canonical == "alpha" && fp == alpha_fp
    });
    assert!(r2.tools.iter().any(|d| d.id == "alpha"), "R2 alpha visible");
    assert!(
        r2.tools.iter().any(|d| d.id == TOOL_SEARCH_ID),
        "R2 tool_search stays while zebra deferred"
    );
    assert_eq!(
        r2.prompt.as_deref(),
        Some(prompt_r1),
        "R2 system prefix must remain byte-identical across partial reveals"
    );

    let r3 = p.model_projection(&tools, |canonical, fp| {
        (canonical == "alpha" && fp == alpha_fp) || (canonical == "zebra" && fp == zebra_fp)
    });
    assert!(
        r3.tools.iter().any(|d| d.id == "alpha") && r3.tools.iter().any(|d| d.id == "zebra"),
        "R3 both revealed tools visible"
    );
    assert!(
        r3.tools.iter().any(|d| d.id == TOOL_SEARCH_ID),
        "R3 append-stable projection keeps tool_search to avoid KV cache busting"
    );
    assert_eq!(
        r3.prompt.as_deref(),
        Some(prompt_r1),
        "R3 system prompt stays byte-identical even after all deferred tools reveal"
    );
}

#[test]
fn detached_only_tools_remain_executable_but_have_no_model_projection() {
    // Cause/effect decision table: R1 Regular+Eager -> visible; R2 Regular+
    // OnDemand -> discoverable/searchable; R3 DetachedOnly under either
    // exposure -> absent from visible and discoverable sets. Constraint: the
    // input descriptor remains unchanged in the canonical executable catalog,
    // so hiding cannot create a second registry or erase Runtime authority.
    let presentation = ToolPresentation::from_overrides([(
        "background_target".to_string(),
        ToolPresentationOverride {
            exposure: Some(ToolExposure::OnDemand),
            ..Default::default()
        },
    )]);
    let target = td("background_target").with_kind(ToolKind::DetachedOnly);
    let regular = td("regular");
    let descriptors = [target.clone(), regular];

    let projected = presentation.model_projection(&descriptors, |_, _| false);
    assert!(
        projected.tools.iter().any(|tool| tool.id == "regular"),
        "R1"
    );
    assert!(
        projected
            .tools
            .iter()
            .all(|tool| tool.id != "background_target"),
        "R3"
    );
    assert_eq!(
        descriptors[0], target,
        "canonical executable descriptor remains"
    );
}

#[test]
fn detached_launcher_hides_every_configured_target_and_derives_exact_schemas() {
    // Cause/effect decision table: R1 configured Regular target -> absent from
    // eager model tools; R2 configured OnDemand/MCP target -> absent from both
    // tool_search and its guidance; R3 launcher -> remains visible with one
    // target-specific oneOf branch per descriptor. Constraint: ids, descriptions
    // and argument schemas are read from the same canonical descriptor slice;
    // the launcher relation contains no copied schema registry.
    let presentation = ToolPresentation::from_overrides([(
        "mcp__srv__lookup".into(),
        ToolPresentationOverride {
            exposure: Some(ToolExposure::OnDemand),
            ..Default::default()
        },
    )]);
    let local = ToolDescriptor::pinned(
        "test",
        "bash",
        "Run a command.",
        serde_json::json!({"type":"object","properties":{"command":{"type":"string"}},"required":["command"]}),
    );
    let remote = ToolDescriptor::pinned(
        "test",
        "mcp__srv__lookup",
        "Look up a record.",
        serde_json::json!({"type":"object","properties":{"key":{"type":"string"}},"required":["key"]}),
    );
    let launcher = ToolDescriptor::pinned(
        "test",
        "run_in_background",
        "Run configured work in the background.",
        serde_json::json!({"type":"object"}),
    )
    .with_detached_targets(["bash".into(), "mcp__srv__lookup".into()]);

    let projection = presentation.model_projection(&[local, remote, launcher], |_, _| false);
    assert_eq!(projection.tools.len(), 1, "R1+R2 only launcher remains");
    assert_eq!(projection.tools[0].id, "run_in_background", "R3");
    assert!(projection.prompt.is_none(), "R2 no discovery guidance leak");
    let schema = projection.tools[0].model_parameters().to_string();
    assert!(
        schema.contains("bash") && schema.contains("command"),
        "R3 local schema"
    );
    assert!(
        schema.contains("mcp__srv__lookup") && schema.contains("key"),
        "R3 MCP schema"
    );
}

#[test]
fn resolve_reverses_an_alias_to_its_canonical_id() {
    let p = ToolPresentation::from_overrides([(
        "mcp__x__y".to_string(),
        ToolPresentationOverride {
            alias: Some("y".into()),
            ..Default::default()
        },
    )]);
    // The single choke: a model call by alias reverses to the canonical id; a
    // non-alias (e.g. an un-renamed tool) passes through untouched.
    assert_eq!(p.resolve("y"), "mcp__x__y");
    assert_eq!(p.resolve("other"), "other");
}

// Cause/effect decision table for the sole ACP plugin-config codec:
// R1 known values + unknown ACP/non-ACP keys -> decode/encode byte value stable;
// R2 clearing an owned value -> remove only that key;
// R3 no ACP keys remain -> remove the empty ACP section;
// R4 unrecognized historical MCP wire -> preserve it byte-for-byte.
#[test]
fn acp_spec_round_trip_preserves_unowned_plugin_configuration() {
    let original = BTreeMap::from([
        ("other".into(), serde_json::json!({"enabled": true})),
        (
            "acp".into(),
            serde_json::json!({
                "compact_window": 120_000,
                "mcp_servers": [{
                    "name": "github",
                    "transport": {"kind": "http", "url": "https://mcp.invalid"}
                }],
                "adapter_extension": {"native": 7}
            }),
        ),
    ]);
    let spec = AcpSpec::from_plugin_config(&original);
    assert_eq!(
        spec.clone().into_plugin_config(original.clone()),
        original,
        "R1"
    );

    let without_window = AcpSpec {
        compact_window: None,
        ..spec
    }
    .into_plugin_config(original);
    assert!(without_window["acp"].get("compact_window").is_none(), "R2");
    assert_eq!(
        without_window["acp"]["adapter_extension"],
        serde_json::json!({"native": 7}),
        "R2"
    );

    assert!(
        !AcpSpec::default()
            .into_plugin_config(BTreeMap::from([(
                "acp".into(),
                serde_json::json!({"compact_window": 1})
            )]))
            .contains_key("acp"),
        "R3"
    );

    let historical = BTreeMap::from([(
        "acp".into(),
        serde_json::json!({
            "compact_window": 7,
            "mcp_servers": [{"name": "legacy", "url": "https://mcp.invalid"}]
        }),
    )]);
    assert_eq!(
        AcpSpec::from_plugin_config(&historical).into_plugin_config(historical.clone()),
        historical,
        "R4"
    );
}

#[test]
fn backend_typed_view_distinguishes_native_and_acp() {
    // Any non-`acp` ref is Native — including the provider axis "genai", which
    // Backend must NOT absorb as a fourth kind.
    assert_eq!(Backend::from_ref("genai"), Backend::Native);
    assert_eq!(Backend::from_ref("default"), Backend::Native);
    assert!(!Backend::from_ref("genai").is_acp());

    // Only exact `acp:<profile>` routes are runnable; a bare family token is
    // authoring syntax and cannot become an execution backend.
    assert!(matches!(Backend::from_ref("acp"), Backend::Invalid(_)));
    assert!(matches!(Backend::from_ref("acp:"), Backend::Invalid(_)));
    assert!(
        matches!(Backend::from_ref("acp:claude"), Backend::Acp(cli) if cli.cli() == "claude" && cli.backend_ref() == "acp:claude")
    );
    assert!(Backend::from_ref("acp:codex").is_acp());

    // The binding's stored `backend_ref` parses to the same typed backend.
    assert!(matches!(
        Backend::from_ref(ModelBinding::new("p", "m", "acp:codex").identity().2),
        Backend::Acp(cli) if cli.cli() == "codex"
    ));

    // `a2a:<endpoint>` is a remote A2A backend.
    assert!(matches!(
        Backend::from_ref("a2a:https://host/a2a"),
        Backend::Remote(endpoint) if endpoint.endpoint() == "https://host/a2a"
    ));
    assert_eq!(
        Backend::from_ref("a2a:https://host/a2a").remote_endpoint(),
        Some("https://host/a2a")
    );
    assert!(matches!(Backend::from_ref("a2a:x"), Backend::Invalid(_)));
    assert!(matches!(Backend::from_ref("a2a:"), Backend::Invalid(_)));
    assert!(matches!(
        Backend::from_ref("a2a:ftp://agent.example"),
        Backend::Invalid(_)
    ));
    assert!(matches!(
        Backend::from_ref(" acp:codex"),
        Backend::Invalid(_)
    ));
    assert!(matches!(Backend::from_ref(""), Backend::Invalid(_)));
}

#[test]
fn backend_owned_candidate_serializes_only_identity_and_model_policy() {
    // Cause graph: exact Worker-local reference + explicit model policy ->
    // immutable BackendOwned candidate. Endpoint and material have no fields.
    //
    // Decision table: Default and Exact both round-trip; changing the policy
    // changes the snapshot data without inventing a model-id sentinel.
    for selection in [BackendModelSelection::Default, BackendModelSelection::Exact] {
        let model = if selection == BackendModelSelection::Default {
            ""
        } else {
            "gpt-exact"
        };
        let candidate = ResolvedModelCandidate::try_backend_owned(
            ModelBinding::new("cred:local", model, "acp:codex"),
            awaken_agent_contract::credential::CredentialRef {
                id: "cred:local".into(),
                revision: 3,
            },
            selection,
            "test",
            "sha256:test-capability",
            Default::default(),
        )
        .expect("coherent backend-owned candidate");
        let wire = serde_json::to_string(&candidate).unwrap();
        assert!(!wire.contains("base_url"));
        assert!(!wire.contains("material"));
        assert_eq!(
            serde_json::from_str::<ResolvedModelCandidate>(&wire).unwrap(),
            candidate
        );
    }
}

#[test]
fn execution_model_selection_is_limited_to_the_published_pool() {
    let mut spec = crate::snapshot::ExecutableAgentSnapshot::builder("agent")
        .model(ModelBinding::new("primary-id", "primary", "native"))
        .model_candidates([ModelBinding::new("fallback-id", "fallback", "native")])
        .build()
        .resolved_spec;
    let unchanged = spec.clone();

    assert!(!spec.select_execution_model("not-published"));
    assert_eq!(
        spec, unchanged,
        "a rejected selector cannot mutate the pool"
    );

    assert!(spec.select_execution_model("fallback"));
    assert_eq!(spec.model_binding.identity().0, "fallback-id");
    assert!(spec.model_candidates.is_empty());
}

#[test]
fn attempt_candidates_add_advisor_without_turning_it_into_a_fallback() {
    // Cause/effect graph: the primary pool controls model failover, while a
    // distinct advisor still needs attempt-fenced credentials and routing.
    // An advisor identical to the primary is one route, not two claims.
    //
    // Decision table:
    // | Rule | pool       | advisor  | attempt set | failover set |
    // | C1   | primary+fb | absent   | 2           | 2            |
    // | C2   | primary+fb | distinct | 3           | 2            |
    // | C3   | primary+fb | primary  | 2           | 2            |
    // | C4   | no match   | distinct | 0           | 0            |
    let mut spec = crate::snapshot::ExecutableAgentSnapshot::builder("agent")
        .model(ModelBinding::new("primary-id", "primary", "native"))
        .model_candidates([ModelBinding::new("fallback-id", "fallback", "native")])
        .build()
        .resolved_spec;
    assert_eq!(spec.attempt_candidates(None).len(), 2, "C1");

    let advisor =
        ResolvedModelCandidate::host(ModelBinding::new("advisor-id", "advisor", "native"));
    spec.plugin_config.agent.advisor = Some(crate::agent_bindings::AgentAdvisorBinding {
        model: "claude-opus-5".into(),
        candidate: advisor.clone(),
    });
    assert_eq!(spec.attempt_candidates(None).len(), 3, "C2");
    assert_eq!(spec.candidate_bindings().len(), 2, "C2");
    assert_eq!(spec.candidate_for_binding(&advisor.binding), Some(&advisor));

    spec.plugin_config.agent.advisor = Some(crate::agent_bindings::AgentAdvisorBinding {
        model: "claude-primary".into(),
        candidate: spec.model_binding.clone(),
    });
    assert_eq!(spec.attempt_candidates(None).len(), 2, "C3");
    assert_eq!(spec.candidate_bindings().len(), 2, "C3");
    assert!(
        spec.attempt_candidates(Some("not-published")).is_empty(),
        "C4"
    );
}

#[test]
fn a_legacy_spec_without_the_defaulted_fields_still_loads() {
    // The `#[serde(default)]` fields (model_candidates, plugin_config,
    // context_policy, tool_presentation) exist so a snapshot compiled before they
    // were added stays loadable. A JSON carrying only the required surface must
    // deserialize with each optional field at its documented default — the very
    // backward-compat promise those attributes make.
    let legacy = serde_json::json!({
        "catalog_fingerprint": "fp-1",
        "instructions": "be concise",
        "max_steps": 8,
        "model_binding": {
            "provider_identity_ref": "p",
            "model_ref": "m",
            "backend_ref": "genai"
        },
        "tool_descriptors": [],
        "plugin_ids": []
    });
    let spec: ResolvedSpec = serde_json::from_value(legacy).expect("legacy spec loads");
    assert!(spec.model_candidates.is_empty());
    assert!(spec.plugin_config.is_empty());
    assert!(spec.tool_presentation.is_empty());
    // An unset context policy sends the whole transcript (KeepAll), unchanged behavior.
    assert_eq!(spec.context_policy, ContextPolicy::KeepAll);
    // A single-model agent yields exactly the primary binding.
    assert_eq!(spec.candidate_bindings().len(), 1);
}

#[test]
fn context_policy_wire_is_internally_tagged_snake_case_and_defaults_to_keep_all() {
    // `tag = "kind"`, `rename_all = "snake_case"`: the unit variant carries just its
    // tag, the struct variant its fields alongside.
    assert_eq!(
        serde_json::to_value(ContextPolicy::KeepAll).unwrap(),
        serde_json::json!({ "kind": "keep_all" })
    );
    assert_eq!(
        serde_json::to_value(ContextPolicy::KeepLast { keep_last: 3 }).unwrap(),
        serde_json::json!({ "kind": "keep_last", "keep_last": 3 })
    );
    // Both directions round-trip, and the derived default is KeepAll.
    let back: ContextPolicy =
        serde_json::from_value(serde_json::json!({ "kind": "keep_last", "keep_last": 0 })).unwrap();
    assert_eq!(back, ContextPolicy::KeepLast { keep_last: 0 });
    assert_eq!(ContextPolicy::default(), ContextPolicy::KeepAll);
}

#[test]
fn content_hash_covers_id_description_and_schema() {
    let base = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({"a": 1}));

    // Same inputs hash equally.
    let same = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({"a": 1}));
    assert_eq!(base.content_hash(), same.content_hash());

    // Any surface change moves the hash.
    let schema_changed = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({"a": 2}));
    let desc_changed = ToolDescriptor::pinned("p", "t", "other", serde_json::json!({"a": 1}));
    let id_changed = ToolDescriptor::pinned("p", "u", "desc", serde_json::json!({"a": 1}));
    assert_ne!(base.content_hash(), schema_changed.content_hash());
    assert_ne!(base.content_hash(), desc_changed.content_hash());
    assert_ne!(base.content_hash(), id_changed.content_hash());
    assert!(base.content_hash().starts_with("p:t:"));
}

#[test]
fn descriptor_state_owns_one_derived_content_identity() {
    // Metamorphic contract: every semantic mutation changes the derived
    // identity; serialization carries the source facts, never a stale hash
    // that could disagree with them.
    let base = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({}));
    let kind_changed = base.clone().with_kind(ToolKind::Advisor);
    let recovery_changed = base
        .clone()
        .with_recovery(awaken_tool_contract::tool::ToolRecoveryPolicy::durable_request());
    let targets_changed = base.clone().with_detached_targets(["target".into()]);
    assert_ne!(base.content_hash(), kind_changed.content_hash());
    assert_ne!(base.content_hash(), recovery_changed.content_hash());
    assert_ne!(base.content_hash(), targets_changed.content_hash());

    let encoded = serde_json::to_value(&base).expect("serialize descriptor facts");
    assert!(encoded.get("content_hash").is_none());
    let decoded: ToolDescriptor =
        serde_json::from_value(encoded).expect("deserialize valid descriptor facts");
    assert_eq!(decoded.content_hash(), base.content_hash());
}

#[test]
fn provider_native_search_projection_survives_the_persisted_descriptor_wire() {
    for projection in [
        ProviderServerTool::OpenAiWebSearch,
        ProviderServerTool::DeepSeekResponsesWebSearch,
        ProviderServerTool::AnthropicWebSearch,
        ProviderServerTool::DeepSeekAnthropicWebSearch,
        ProviderServerTool::GeminiWebSearch,
        ProviderServerTool::VertexWebSearch,
    ] {
        let descriptor = ToolDescriptor::pinned(
            "builtin:web",
            "web_search",
            "search",
            serde_json::json!({"type": "object"}),
        )
        .with_provider_server_tool(projection.clone());
        let encoded = serde_json::to_value(&descriptor).expect("persist descriptor");
        let decoded: ToolDescriptor = serde_json::from_value(encoded).expect("restore descriptor");
        assert_eq!(decoded.provider_server_tool, Some(projection));
        assert_eq!(decoded.content_hash(), descriptor.content_hash());
    }
}

#[test]
fn persisted_descriptor_namespace_has_one_versioned_decode_boundary() {
    // Cause/effect graph: C1=the current namespace fact is present;
    // C2=only the former derived content_hash is present; C3=that legacy hash
    // binds the exact descriptor id and a 16-hex digest; C4=an old semantic
    // kind/recovery suffix follows the digest. E1=construct the descriptor from
    // source facts; E2=recover the one namespace; E3=fail closed.
    //
    // | Rule | C1 | C2 | C3 | C4 | Effect |
    // | R1   | Y  | -  | -  | -  | E1     |
    // | R2   | N  | Y  | Y  | N  | E1+E2  |
    // | R3   | N  | Y  | Y  | Y  | E1+E2  |
    // | R4   | N  | N  | -  | -  | E3     |
    // | R5   | N  | Y  | N  | -  | E3     |
    let current = ToolDescriptor::pinned("fixture", "fixture_tool", "run", serde_json::json!({}));
    let current_wire = serde_json::to_value(&current).expect("R1 serialize current facts");
    let current_round_trip: ToolDescriptor =
        serde_json::from_value(current_wire).expect("R1 decode current facts");
    assert_eq!(current_round_trip.content_hash(), current.content_hash());

    for legacy_hash in [
        "fixture:fixture_tool:0123456789abcdef",
        "fixture:fixture_tool:0123456789abcdef:kind:Advisor:recovery:{}",
    ] {
        let decoded: ToolDescriptor = serde_json::from_value(serde_json::json!({
            "content_hash": legacy_hash,
            "id": "fixture_tool",
            "description": "run",
            "parameters": {}
        }))
        .expect("R2/R3 decode persisted descriptor facts");
        assert!(decoded.content_hash().starts_with("fixture:fixture_tool:"));
    }

    for invalid in [
        serde_json::json!({
            "id": "fixture_tool",
            "description": "run",
            "parameters": {}
        }),
        serde_json::json!({
            "content_hash": "fixture:other:0123456789abcdef",
            "id": "fixture_tool",
            "description": "run",
            "parameters": {}
        }),
    ] {
        assert!(serde_json::from_value::<ToolDescriptor>(invalid).is_err());
    }
}

#[test]
fn persisted_invalid_tool_schema_never_constructs_a_descriptor() {
    let descriptor = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({}));
    let mut encoded = serde_json::to_value(descriptor).expect("serialize descriptor");
    encoded["parameters"] = serde_json::json!({"type": "string"});
    assert!(serde_json::from_value::<ToolDescriptor>(encoded).is_err());
}

#[test]
fn model_tool_schema_normalization_decision_table() {
    // Cause graph: C1=root is an object, C2=root type is object,
    // C3=properties is missing/object/invalid, C4=nested array lacks items.
    // Effects: E1=canonical schema, E2=preserve valid fields,
    // E3=reject before provider I/O.
    //
    // | Rule | C1 | C2 | C3      | C4 | Effect |
    // | R1   | Y  | Y  | missing | -  | E1     |
    // | R2   | Y  | -  | missing | -  | E1     |
    // | R3   | Y  | Y  | object  | Y  | E1+E2  |
    // | R4   | Y  | Y  | invalid | -  | E3     |
    // | R5   | N  | -  | -       | -  | E3     |
    // | R6   | Y  | N  | -       | -  | E3     |
    let missing_properties =
        normalize_model_tool_schema(serde_json::json!({"type":"object"})).expect("R1");
    assert_eq!(missing_properties["properties"], serde_json::json!({}));

    let empty = normalize_model_tool_schema(serde_json::json!({})).expect("R2");
    assert_eq!(empty["type"], "object");
    assert_eq!(empty["properties"], serde_json::json!({}));

    let nested = normalize_model_tool_schema(serde_json::json!({
        "type":"object",
        "properties": {
            "filters": {
                "type":"object",
                "properties": {
                    "literal": {
                        "const": {"type":"object"}
                    }
                }
            },
            "names": {"type":"array"}
        },
        "additionalProperties": false
    }))
    .expect("R3");
    assert!(nested["properties"]["filters"]["properties"].is_object());
    assert_eq!(
        nested["properties"]["names"]["items"],
        serde_json::json!({})
    );
    assert_eq!(
        nested["properties"]["filters"]["properties"]["literal"]["const"],
        serde_json::json!({"type":"object"}),
        "R3 preserves instance-valued schema metadata"
    );
    assert_eq!(nested["additionalProperties"], false);

    assert!(
        normalize_model_tool_schema(serde_json::json!({"type":"object","properties":[]})).is_err(),
        "R4"
    );
    let nested_prop_err = normalize_model_tool_schema(serde_json::json!({
        "type": "object",
        "properties": {
            "nested": { "type": "object", "properties": [] }
        }
    }))
    .unwrap_err();
    assert!(
        nested_prop_err
            .to_string()
            .contains("$.properties.nested.properties"),
        "nested property error must report exact path: {nested_prop_err}"
    );
    let nested_allof_err = normalize_model_tool_schema(serde_json::json!({
        "type": "object",
        "allOf": [
            { "type": "object", "properties": "bad" }
        ]
    }))
    .unwrap_err();
    assert!(
        nested_allof_err
            .to_string()
            .contains("$.allOf[0].properties"),
        "nested array keyword error must report exact path: {nested_allof_err}"
    );
    assert!(
        normalize_model_tool_schema(serde_json::json!(null)).is_err(),
        "R5"
    );
    assert!(
        normalize_model_tool_schema(serde_json::json!({"type":"string"})).is_err(),
        "R6"
    );
}

#[test]
fn model_tool_schema_simplifies_optional_nullables_and_homogeneous_tuples() {
    // Cause/effect decision table:
    // C1 property nullable union `["T", "null"]` vs non-null multi-union `["string", "integer"]`
    // C2 property required vs optional
    // C3 array `items` homogeneous tuple `[S, S]` vs heterogeneous tuple `[S1, S2]`
    // Rules:
    // R1: optional `["integer", "null"]` -> scalar `"integer"` (bounds preserved)
    // R2: optional `["array", "null"]` + homogeneous tuple `[int, int]` -> `"array"` + scalar `items` + minItems/maxItems
    // R3: required `["string", "null"]` -> preserves `["string", "null"]`
    // R4: heterogeneous tuple `[string, integer]` -> preserves tuple array
    // R5: optional non-null multi-union `["string", "integer"]` -> preserved
    let normalized = normalize_model_tool_schema(serde_json::json!({
        "type": "object",
        "properties": {
            "timeout_ms": {
                "type": ["integer", "null"],
                "minimum": 0,
                "maximum": 600000
            },
            "view_range": {
                "type": ["array", "null"],
                "items": [
                    { "type": "integer", "format": "int64" },
                    { "type": "integer", "format": "int64" }
                ],
                "minItems": 2,
                "maxItems": 2
            },
            "required_note": {
                "type": ["string", "null"]
            },
            "pair": {
                "type": "array",
                "items": [
                    { "type": "string" },
                    { "type": "integer" }
                ]
            },
            "flexible": {
                "type": ["string", "integer"]
            }
        },
        "required": ["required_note"]
    }))
    .expect("valid schema");

    assert_eq!(
        normalized["properties"]["timeout_ms"]["type"], "integer",
        "R1"
    );
    assert_eq!(
        normalized["properties"]["timeout_ms"]["maximum"], 600000,
        "R1 bounds"
    );

    assert_eq!(
        normalized["properties"]["view_range"]["type"], "array",
        "R2"
    );
    assert_eq!(
        normalized["properties"]["view_range"]["items"],
        serde_json::json!({"type": "integer", "format": "int64"}),
        "R2 homogeneous tuple collapsed"
    );
    assert_eq!(
        normalized["properties"]["view_range"]["minItems"], 2,
        "R2 minItems"
    );
    assert_eq!(
        normalized["properties"]["view_range"]["maxItems"], 2,
        "R2 maxItems"
    );

    assert_eq!(
        normalized["properties"]["required_note"]["type"],
        serde_json::json!(["string", "null"]),
        "R3 required nullable preserved"
    );
    assert!(
        normalized["properties"]["pair"]["items"].is_array(),
        "R4 heterogeneous tuple preserved"
    );
    assert_eq!(
        normalized["properties"]["flexible"]["type"],
        serde_json::json!(["string", "integer"]),
        "R5 non-null union preserved"
    );
}

#[test]
fn pinned_descriptor_hashes_the_canonical_provider_schema() {
    // R1: a legacy-compatible empty object and an explicit zero-argument
    // object describe the same provider surface, so they must converge to
    // one schema and one content identity.
    let omitted = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({}));
    let explicit = ToolDescriptor::pinned(
        "p",
        "t",
        "desc",
        serde_json::json!({"type":"object","properties":{}}),
    );
    assert_eq!(omitted.parameters, explicit.parameters);
    assert_eq!(omitted.content_hash(), explicit.content_hash());
}

#[test]
fn content_hash_is_length_prefixed_against_field_concatenation_collisions() {
    // Without length-prefixing, ("ab","c") and ("a","bc") would concatenate to
    // the same byte stream and collide. The id is part of the readable prefix,
    // so vary the description/schema boundary where the digest actually matters.
    let recovery = awaken_tool_contract::tool::ToolRecoveryPolicy::default();
    let a = content_hash(
        "p",
        "t",
        "ab",
        &serde_json::json!("c"),
        ToolKind::Regular,
        &Default::default(),
        &recovery,
        None,
        super::ToolResultTrust::Default,
    );
    let b = content_hash(
        "p",
        "t",
        "a",
        &serde_json::json!("bc"),
        ToolKind::Regular,
        &Default::default(),
        &recovery,
        None,
        super::ToolResultTrust::Default,
    );
    let untrusted = content_hash(
        "p",
        "t",
        "ab",
        &serde_json::json!("c"),
        ToolKind::Regular,
        &Default::default(),
        &recovery,
        None,
        super::ToolResultTrust::UntrustedExternal,
    );
    assert_ne!(a, b);
    assert_ne!(a, untrusted);
}

#[test]
fn content_hash_is_deterministic_sha256_hex() {
    // Portable digest: the same inputs always yield the same 16 hex chars, and
    // the tail is valid lowercase hex (not a platform-dependent SipHash value).
    let h = ToolDescriptor::pinned("p", "t", "desc", serde_json::json!({"a": 1})).content_hash();
    let tail = h.rsplit(':').next().unwrap();
    assert_eq!(tail.len(), 16);
    assert!(
        tail.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
}

#[test]
fn openrouter_server_tool_parameters_reject_illegal_states_at_decode() {
    // Cause/effect table: T1 Tool Search limit 1..=50 -> constructible; T2 zero
    // or 51 -> rejected; W1 known typed Web option -> constructible; W2 unknown
    // option or zero count -> rejected. Provider adapters therefore never need
    // to reinterpret an arbitrary JSON bag or repair invalid publication state.
    use super::{OpenRouterWebFetchParameters, OpenRouterWebSearchParameters};

    let search: OpenRouterWebSearchParameters = serde_json::from_value(serde_json::json!({
        "engine": "exa",
        "max_results": 5,
        "max_total_results": 15,
        "search_context_size": "medium"
    }))
    .expect("known OpenRouter search parameters");
    assert_eq!(search.max_results.unwrap().get(), 5);
    assert!(
        serde_json::from_value::<OpenRouterWebSearchParameters>(
            serde_json::json!({"max_results": 0})
        )
        .is_err()
    );
    assert!(
        serde_json::from_value::<OpenRouterWebSearchParameters>(serde_json::json!({"extra": true}))
            .is_err()
    );
    assert!(
        serde_json::from_value::<OpenRouterWebFetchParameters>(
            serde_json::json!({"max_content_tokens": 0})
        )
        .is_err()
    );
}

#[test]
fn model_binding_parse_admits_only_a_complete_identity() {
    // The three coordinates are the whole comparison identity, so a blank one
    // is a wildcard that makes two candidates on different provider accounts
    // compare equal. Emptiness is licensed by the backend kind and nothing
    // else; whitespace is never a coordinate.
    //
    // | Rule | provider   | model     | backend                  | Effect   |
    // | B1   | stated     | stated    | native                   | admitted |
    // | B2   | blank      | stated    | native                   | rejected |
    // | B3   | stated     | blank     | native                   | rejected |
    // | B4   | blank      | blank     | acp:codex                | admitted |
    // | B5   | stated     | blank     | acp:codex                | admitted |
    // | B6   | blank      | blank     | a2a:https://agent.test   | admitted |
    // | B7   | stated     | stated    | "" (no backend)          | rejected |
    // | B8   | stated     | stated    | "acp" (incomplete route) | rejected |
    // | B9   | " padded " | stated    | native                   | rejected |
    let table = [
        ("B1", "openai", "m-first", "genai", true),
        ("B2", "", "m-first", "genai", false),
        ("B3", "openai", "", "genai", false),
        ("B4", "", "", "acp:codex", true),
        ("B5", "cred:local", "", "acp:codex", true),
        ("B6", "", "", "a2a:https://agent.test", true),
        ("B7", "openai", "m-first", "", false),
        ("B8", "openai", "m-first", "acp", false),
        ("B9", " openai ", "m-first", "genai", false),
    ];
    for (rule, provider, model, backend, admitted) in table {
        let parsed = ModelBinding::parse(provider, model, backend);
        assert_eq!(parsed.is_ok(), admitted, "{rule}");
        if let Ok(binding) = parsed {
            assert_eq!(binding.identity(), (provider, model, backend), "{rule}");
        }
    }

    // The rejected producer is exactly the shape that once let a pinned model
    // resolve onto a second provider account: two native candidates that state
    // no provider identity would be indistinguishable to the publication fence.
    // Since `new` applies the same admission as `parse`, that shape can no
    // longer exist in memory at all: both doors refuse it.
    assert!(
        ModelBinding::parse("", "m-first", "genai").is_err(),
        "parse refuses the collapsing producer"
    );
    assert!(
        std::panic::catch_unwind(|| ModelBinding::new("", "m-first", "genai")).is_err(),
        "new refuses the collapsing producer instead of building it"
    );
}

#[test]
fn model_binding_deserialization_fails_closed_on_an_incomplete_identity() {
    // A durable snapshot is a producer too. Deserialization goes through the
    // same admission as every other producer, so a binding written before the
    // rule cannot be restored straight into a comparison fence.
    //
    // | Rule | wire value                                   | Effect   |
    // | D1   | complete native binding                      | admitted |
    // | D2   | native binding with no provider identity     | rejected |
    // | D3   | native binding with no model                 | rejected |
    // | D4   | backend-owned ACP binding with both blank    | admitted |
    // | D5   | binding whose backend is not a route         | rejected |
    let table = [
        (
            "D1",
            r#"{"provider_identity_ref":"openai","model_ref":"m","backend_ref":"genai"}"#,
            true,
        ),
        (
            "D2",
            r#"{"provider_identity_ref":"","model_ref":"m","backend_ref":"genai"}"#,
            false,
        ),
        (
            "D3",
            r#"{"provider_identity_ref":"openai","model_ref":"","backend_ref":"genai"}"#,
            false,
        ),
        (
            "D4",
            r#"{"provider_identity_ref":"","model_ref":"","backend_ref":"acp:codex"}"#,
            true,
        ),
        (
            "D5",
            r#"{"provider_identity_ref":"openai","model_ref":"m","backend_ref":""}"#,
            false,
        ),
    ];
    for (rule, wire, admitted) in table {
        let decoded = serde_json::from_str::<ModelBinding>(wire);
        assert_eq!(decoded.is_ok(), admitted, "{rule}: {wire}");
    }

    // The admitted wire shape is still the three coordinates, unchanged: the
    // coherence proof is an invariant, never a fourth durable field.
    let binding = ModelBinding::parse("openai", "m", "genai").expect("D1");
    assert_eq!(
        serde_json::to_value(&binding).expect("serializes"),
        serde_json::json!({
            "provider_identity_ref": "openai",
            "model_ref": "m",
            "backend_ref": "genai"
        })
    );
}

#[test]
fn model_binding_equality_is_the_stated_identity_tuple() {
    // Equality is a decision (publication dedup, brokered-grant admission), so
    // it must answer one stated question. Every coordinate is significant and
    // each one alone distinguishes two bindings.
    //
    // | Rule | differing coordinate | Effect    |
    // | E1   | none                 | equal     |
    // | E2   | provider identity    | not equal |
    // | E3   | model                | not equal |
    // | E4   | backend              | not equal |
    let base = ModelBinding::parse("openai", "m-first", "genai").expect("E1");
    assert_eq!(base.identity(), ("openai", "m-first", "genai"));
    let variants = [
        ("E2", ModelBinding::parse("azure", "m-first", "genai")),
        ("E3", ModelBinding::parse("openai", "m-second", "genai")),
        ("E4", ModelBinding::parse("openai", "m-first", "acp:codex")),
    ];
    let mut fence = std::collections::BTreeSet::new();
    assert!(fence.insert(base.clone()), "E1 first insert");
    assert!(
        !fence.insert(base.clone()),
        "E1 exact replay is a duplicate"
    );
    for (rule, variant) in variants {
        let variant = variant.expect(rule);
        assert_ne!(base, variant, "{rule}");
        assert_ne!(base.identity(), variant.identity(), "{rule}");
        assert!(fence.insert(variant), "{rule} is a distinct fence entry");
    }
    assert_eq!(fence.len(), 4);
}

#[test]
fn durable_operator_capability_is_exact_backend_data_not_a_support_claim() {
    // D2 Native/ACP contract tags are distinct and versioned; D3 A2A and
    // invalid backends stay unsupported. Merely compiling these labels
    // cannot mark a registry, current Worker or old frozen Run supported.
    assert_eq!(
        durable_operator_requirement("native")
            .map(|required| (required.boundary, required.capability)),
        Some((
            DurableInput::BeforeInferenceV1,
            "operator-input-before-inference-v1:native-runtime".into()
        ))
    );
    assert_eq!(
        durable_operator_requirement("acp:claude")
            .map(|required| (required.boundary, required.capability)),
        Some((
            DurableInput::OpaqueStepV1,
            "operator-input-host-turn-v1:acp:claude".into()
        ))
    );
    assert_ne!(
        durable_operator_requirement("native"),
        durable_operator_requirement("acp:claude")
    );
    assert!(durable_operator_requirement("a2a:https://remote.example").is_none());
    assert!(durable_operator_requirement("acp:").is_none());
}
