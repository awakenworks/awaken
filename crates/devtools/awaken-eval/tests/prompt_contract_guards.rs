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
