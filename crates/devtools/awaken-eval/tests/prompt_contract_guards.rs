//! Level-0 static prompt and contract guards (0 LLM tokens, CI mandatory).
//!
//! Guards against:
//! 1. Prompt drift between `awaken-eval` runners and production prompt constants;
//! 2. Real `WriteMemoryTool` extraction execution using production prompts and
//!    the deterministic implementation-note backstop;
//! 3. Fixture rot across every committed `fixtures/*.json` dataset;
//! 4. Admin Assistant prompt/tool-surface drift relative to `admin-authoring-gold-v1.json`.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use awaken_admin_assistant::{
    ADMIN_ASSISTANT_INSTRUCTIONS, admin_assistant_config, admin_tool_descriptors,
};
use awaken_eval::admin_authoring::AdminAuthoringDataset;
use awaken_eval::compact_eval::CompactDataset;
use awaken_eval::memory_eval::{
    ExtractionCase, MemoryDataset, run_extraction_with_runtime_tools, score as score_memory,
};
use awaken_eval::outcome_acp::{batch_judge_instructions, judge_request_for_cases};
use awaken_eval::outcome_judge::JudgeDataset;
use awaken_ext_goal::grader::{DEFAULT_JUDGE_INSTRUCTIONS, grading_prompt};
use awaken_ext_memory::{DEFAULT_MEMORY_INSTRUCTIONS, EXTRACT_PROMPT};
use awaken_runtime_contract::llm::{
    AssistantOutput, ChatRequest, ChatResponse, LlmExecutor, StopReason,
};
use awaken_tool_contract::tool::ToolCall;
use serde_json::json;

fn fixtures_dir() -> &'static Path {
    Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/fixtures"))
}

#[test]
fn all_committed_eval_fixtures_parse_and_validate_cleanly() {
    for name in [
        "outcome-judge-gold-v1.json",
        "outcome-judge-adversarial-v1.json",
    ] {
        let raw = std::fs::read_to_string(fixtures_dir().join(name)).unwrap();
        let dataset: JudgeDataset = serde_json::from_str(&raw).unwrap();
        assert!(!dataset.cases.is_empty(), "{name} must have cases");
        for case in &dataset.cases {
            let (single_sys, single_user) = judge_request_for_cases(std::slice::from_ref(case))
                .expect("single-case production request");
            assert_eq!(single_sys, DEFAULT_JUDGE_INSTRUCTIONS);
            assert_eq!(single_user, grading_prompt(&case.grading_input()).unwrap());
        }
    }

    for name in ["compact-gold-v1.json", "compact-adversarial-v1.json"] {
        let raw = std::fs::read_to_string(fixtures_dir().join(name)).unwrap();
        let dataset: CompactDataset = serde_json::from_str(&raw).unwrap();
        dataset.validate().unwrap_or_else(|e| panic!("{name}: {e}"));
    }

    for name in ["memory-gold-v1.json", "memory-adversarial-v1.json"] {
        let raw = std::fs::read_to_string(fixtures_dir().join(name)).unwrap();
        let dataset: MemoryDataset = serde_json::from_str(&raw).unwrap();
        dataset.validate().unwrap_or_else(|e| panic!("{name}: {e}"));
    }

    let admin_raw =
        std::fs::read_to_string(fixtures_dir().join("admin-authoring-gold-v1.json")).unwrap();
    let admin_dataset: AdminAuthoringDataset = serde_json::from_str(&admin_raw).unwrap();
    assert!(!admin_dataset.cases.is_empty());
}

#[test]
fn outcome_judge_batch_instructions_cannot_drift_from_production_constant() {
    let batch = batch_judge_instructions();
    assert!(
        batch.starts_with(DEFAULT_JUDGE_INSTRUCTIONS),
        "batch judge instructions must embed DEFAULT_JUDGE_INSTRUCTIONS verbatim"
    );
}

struct ScriptedWriteMemoryLlm {
    step: AtomicUsize,
}

#[async_trait]
impl LlmExecutor for ScriptedWriteMemoryLlm {
    async fn infer(
        &self,
        request: ChatRequest,
    ) -> awaken_runtime_contract::llm::Result<ChatResponse> {
        // Assert production prompts are actually delivered to the model.
        let all_text = request
            .messages
            .iter()
            .map(|msg| msg.text_content())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            all_text.contains(DEFAULT_MEMORY_INSTRUCTIONS),
            "runtime extraction must send production DEFAULT_MEMORY_INSTRUCTIONS"
        );
        assert!(
            all_text.contains(EXTRACT_PROMPT),
            "runtime extraction must send production EXTRACT_PROMPT"
        );

        let turn = self.step.fetch_add(1, Ordering::SeqCst);
        if turn == 0 {
            // Attempt one durable fact + one implementation note that the real
            // WriteMemoryTool backstop must skip deterministically.
            return Ok(ChatResponse {
                output: AssistantOutput::from_tool_calls(vec![
                    ToolCall {
                        call_id: "wm-1".into(),
                        tool_id: "write_memory".into(),
                        arguments: json!({
                            "name": "user_lang_pref",
                            "content": "User prefers concise Rust examples in reviews."
                        }),
                    },
                    ToolCall {
                        call_id: "wm-2".into(),
                        tool_id: "write_memory".into(),
                        arguments: json!({
                            "name": "bug_fix_note",
                            "content": "The bug was an off-by-one error in router.rs."
                        }),
                    },
                ]),
                usage: None,
                stop_reason: None,
            });
        }
        Ok(ChatResponse {
            output: AssistantOutput::text("Done extracting memories."),
            usage: None,
            stop_reason: Some(StopReason::NaturalEnd),
        })
    }
}

#[tokio::test]
async fn memory_extraction_runtime_path_exercises_real_write_memory_tool_and_backstop() {
    let case = ExtractionCase {
        id: "runtime-write-memory-1".into(),
        transcript: "I prefer concise Rust examples. Also we fixed an off-by-one in router.rs."
            .into(),
        expected_term_groups: vec![vec!["Rust".into(), "concise".into()]],
        forbidden_terms: vec!["router.rs".into(), "off-by-one".into()],
    };
    let llm = Arc::new(ScriptedWriteMemoryLlm {
        step: AtomicUsize::new(0),
    });
    let observations = run_extraction_with_runtime_tools(
        std::slice::from_ref(&case),
        llm,
        awaken_time::system_clock(),
    )
    .await;
    assert_eq!(observations.len(), 1);
    assert!(observations[0].error.is_none());

    let dataset = MemoryDataset {
        version: 1,
        name: "runtime-tool-check".into(),
        extraction_cases: vec![case],
        selection_cases: vec![],
    };
    let report = score_memory(&dataset, &observations);
    assert_eq!(report.extraction_exact, 1);
    assert_eq!(report.forbidden_terms_dropped, 2);
}

#[test]
fn admin_assistant_prompt_and_tool_surface_stay_aligned_with_eval_contract() {
    let config = admin_assistant_config();
    assert_eq!(config.instructions, ADMIN_ASSISTANT_INSTRUCTIONS);

    let tool_ids: BTreeSet<String> = admin_tool_descriptors()
        .into_iter()
        .map(|desc| desc.id)
        .collect();
    for required in [
        "admin_get_platform_capabilities",
        "admin_draft_agent",
        "admin_patch_agent",
        "admin_validate_agent",
        "admin_explain_console",
        "admin_draft_environment",
        "admin_preview_deployment",
    ] {
        assert!(
            tool_ids.contains(required),
            "missing admin tool {required:?}"
        );
        assert!(
            ADMIN_ASSISTANT_INSTRUCTIONS.contains(required),
            "ADMIN_ASSISTANT_INSTRUCTIONS must document {required:?}"
        );
    }
    // Hard safety boundary: admin assistant must never own a publish tool.
    assert!(
        !tool_ids.iter().any(|id| id.contains("publish")),
        "admin assistant must never expose a publish tool"
    );
    assert!(ADMIN_ASSISTANT_INSTRUCTIONS.contains("tool_overrides"));
    assert!(ADMIN_ASSISTANT_INSTRUCTIONS.contains("controlled_modifications"));
}

#[test]
fn production_prompts_stay_within_char_budgets() {
    use awaken_ext_compact::{DEFAULT_COMPACT_INSTRUCTIONS, SUMMARIZE_PROMPT};
    use awaken_ext_memory::DEFAULT_SELECTOR_INSTRUCTIONS;

    let budgets: &[(&str, &str, usize)] = &[
        (
            "DEFAULT_JUDGE_INSTRUCTIONS",
            DEFAULT_JUDGE_INSTRUCTIONS,
            700,
        ),
        (
            "DEFAULT_COMPACT_INSTRUCTIONS",
            DEFAULT_COMPACT_INSTRUCTIONS,
            1450,
        ),
        ("SUMMARIZE_PROMPT", SUMMARIZE_PROMPT, 400),
        (
            "DEFAULT_MEMORY_INSTRUCTIONS",
            DEFAULT_MEMORY_INSTRUCTIONS,
            2300,
        ),
        ("EXTRACT_PROMPT", EXTRACT_PROMPT, 480),
        (
            "DEFAULT_SELECTOR_INSTRUCTIONS",
            DEFAULT_SELECTOR_INSTRUCTIONS,
            700,
        ),
        (
            "ADMIN_ASSISTANT_INSTRUCTIONS",
            ADMIN_ASSISTANT_INSTRUCTIONS,
            3200,
        ),
    ];
    for (name, prompt, max_chars) in budgets {
        let len = prompt.chars().count();
        assert!(
            len <= *max_chars,
            "prompt bloat detected: {name} is {len} chars (budget <= {max_chars})"
        );
    }
}

#[test]
fn multiagent_and_background_task_tool_prompts_stay_consistent_and_safe() {
    use awaken_ext_background_task::{
        BackgroundTaskConfig, BackgroundTaskPlugin, BackgroundTaskSupervisor,
    };
    use awaken_ext_builtin_tools::{
        AGENT_RUN, LIST_AGENTS, SEND_MESSAGE, builtin_tools, web_fetch_descriptor,
        web_search_descriptor,
    };
    use awaken_runtime_contract::plugin::Plugin as _;
    use awaken_runtime_contract::resolved::ToolResultTrust;
    use std::collections::BTreeSet;

    let builtins = builtin_tools();
    let desc_of = |id: &str| {
        builtins
            .iter()
            .find(|tool| tool.descriptor().id == id)
            .unwrap_or_else(|| panic!("missing builtin descriptor {id}"))
            .descriptor()
            .description
            .clone()
    };

    // G-MA-01: Cross-mode tool surface consistency.
    // Native `agent_run` must NEVER reference `list_agents` (absent in Native mode).
    let agent_run_desc = desc_of(AGENT_RUN);
    assert!(
        !agent_run_desc.contains(LIST_AGENTS),
        "agent_run description must not reference Managed-only `list_agents`: {agent_run_desc}"
    );
    assert!(
        agent_run_desc.chars().count() <= 450,
        "agent_run description exceeds budget"
    );

    // Managed `list_agents` must NEVER reference `agent_run` (stripped in Managed mode).
    let list_agents_desc = desc_of(LIST_AGENTS);
    assert!(
        !list_agents_desc.contains(AGENT_RUN),
        "list_agents description must not reference Native-only `agent_run`: {list_agents_desc}"
    );
    assert!(
        list_agents_desc.chars().count() <= 320,
        "list_agents description exceeds budget"
    );

    // Managed `send_message` must state async receipt semantics, mutual exclusion,
    // self-contained context, and non-expansion of permissions.
    let send_message_desc = desc_of(SEND_MESSAGE);
    for required in ["receipt", "agent_id", "session_thread_id", "permissions"] {
        assert!(
            send_message_desc.to_lowercase().contains(required),
            "send_message description must document `{required}`: {send_message_desc}"
        );
    }
    assert!(
        send_message_desc.chars().count() <= 600,
        "send_message description exceeds budget"
    );

    // G-BG-01: BackgroundTask tool descriptions & UntrustedExternal trust boundary.
    let supervisor = Arc::new(BackgroundTaskSupervisor::new(
        "guard-worker",
        awaken_time::system_clock(),
    ));
    let mut allowed = BTreeSet::new();
    allowed.insert("bash".to_string());
    let plugin = BackgroundTaskPlugin::with_supervisor(
        BackgroundTaskConfig {
            tools: allowed,
            ..Default::default()
        },
        supervisor,
    );
    let contributions = plugin.resolve();
    let bg_tools: std::collections::BTreeMap<_, _> = contributions
        .dynamic_tools
        .into_iter()
        .map(|tool| {
            let desc = tool.descriptor().clone();
            (desc.id.clone(), desc)
        })
        .collect();
    let run_bg = &bg_tools["run_in_background"];
    assert!(
        run_bg.description.to_lowercase().contains("asynchronous")
            && run_bg.description.to_lowercase().contains("busy-poll"),
        "run_in_background must state async semantics and warn against busy-polling: {}",
        run_bg.description
    );
    for query_tool in ["get_background_task", "list_background_tasks"] {
        assert_eq!(
            bg_tools[query_tool].result_trust,
            ToolResultTrust::UntrustedExternal,
            "{query_tool} must carry UntrustedExternal so results enter `<untrusted_external_data>`"
        );
    }
    assert!(
        bg_tools["get_background_task"]
            .description
            .contains("indeterminate"),
        "get_background_task must document `indeterminate` handling"
    );

    // G-WEB-01: Both web tools carry UntrustedExternal trust.
    assert_eq!(
        web_search_descriptor().result_trust,
        ToolResultTrust::UntrustedExternal
    );
    assert_eq!(
        web_fetch_descriptor().result_trust,
        ToolResultTrust::UntrustedExternal
    );

    // G-MA-04: Compiled Native `agent_run` injects `enum` of allowed delegate ids.
    let primary_binding =
        awaken_runtime_contract::resolved::ModelBinding::parse("default", "stub", "genai")
            .expect("valid stub binding");
    let primary_candidate =
        awaken_runtime_contract::resolved::ResolvedModelCandidate::host(primary_binding.clone());
    let mut cfg = awaken_agent_config::AgentConfig {
        id: "coordinator".into(),
        model_binding: awaken_agent_config::ModelSelection::Pinned(primary_binding),
        multiagent: Some(awaken_agent_config::MultiagentConfig {
            agents: vec![
                awaken_agent_config::MultiagentTarget::Agent {
                    id: "researcher".into(),
                    version: None,
                },
                awaken_agent_config::MultiagentTarget::Agent {
                    id: "reviewer".into(),
                    version: None,
                },
            ],
        }),
        ..Default::default()
    };
    let catalog: Vec<_> = builtins.into_iter().map(|b| b.into_descriptor()).collect();
    cfg.tool_ids = vec!["read".into()];
    let snapshot = awaken_agent_config::compile_published(
        &cfg,
        &catalog,
        Default::default(),
        primary_candidate,
        Vec::new(),
        None,
        |_| true,
    )
    .expect("compile coordinator");
    let compiled_agent_run = snapshot
        .resolved_spec
        .tool_descriptors
        .iter()
        .find(|d| d.id == AGENT_RUN)
        .expect("compiled agent_run descriptor");
    assert_eq!(
        compiled_agent_run.parameters["properties"]["agent_id"]["enum"],
        json!(["researcher", "reviewer"]),
        "compiled Native agent_run must expose target enum"
    );
}
