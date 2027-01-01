// @formal entrypoint compaction.artifact_identity_coverage_and_content_fail_closed
// @formal entrypoint context.window_anchor_preserves_complete_prefix_coverage
//! Compaction as a plugin hook.
//!
//! [`CompactPlugin`] contributes a `BeforeInference` [`PhaseHook`] symmetric with
//! memory recall: on a long conversation it summarizes the older messages through
//! an injected ordinary Agent-backed tool and injects the summary as **request-only**
//! context (never committed, G13). A successful fold activates the Run-scoped
//! [`ContextWindow`], so summary + optional bridge + kept tail cover the whole
//! conversation; before that, the kernel keeps all history. Summarization runs at
//! most once per run, gated on the run-scoped
//! [`ContextMessages`] state so it replays across steps and a resumed run
//! instead of recomputing (ADR-0055).

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::agent::SUMMARIZE_PROMPT;
use crate::backend::{CompactArtifact, CompactBackend, CompactRequest};
use crate::config::CompactConfig;
use crate::fold::{prefetch_fold_point, token_fold_point};
use crate::tokens::estimate_tokens_with_prunes;
#[cfg(test)]
use crate::tokens::{IMAGE_ESTIMATE_CHARS, estimate_tokens, image_count};
use async_trait::async_trait;
#[cfg(test)]
use awaken_agent_contract::agent::content::ContentBlock;
use awaken_agent_contract::agent::content::elide_tool_result_images;
use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
use awaken_agent_contract::agent::state::{StateKey, Store};
use awaken_agent_contract::content_fingerprint;
use awaken_runtime_contract::compaction::RunCompactionMarker;
use awaken_runtime_contract::plugin::{
    CapabilityBound, ContextMessages, ContextWindow, ContextWindowPlan, Contributions,
    HookReaction, IdBound, LastPromptUsage, PhaseContext, PhaseHook, PhaseHookPoint, Plugin,
    PluginConfigError, PluginManifest, ToolResultPruneMap,
};

/// Calibrate the heuristic token estimate against the last observed
/// provider-reported `prompt_tokens` when present in thread state.
///
/// The provider report captures tokenizer nuances plus system-prompt and
/// tool-schema overhead that transcript-only heuristics cannot observe. When
/// micro-compaction newly pruned messages inside the already-measured prefix
/// before a post-prune usage report arrived, subtract the exact prefix savings
/// so `effective_tokens` never rebounds. Taking `max(heuristic, calibrated)`
/// preserves fail-closed compaction if a mock/under-reporting provider emits
/// tiny usage while lifting the estimate to real billing truth on production
/// models.
fn calibrated_tokens(
    conversation: &[Message],
    prunes: &BTreeMap<String, String>,
    state: &Store,
) -> u64 {
    let heuristic = estimate_tokens_with_prunes(conversation, prunes);
    let Ok(snap) = LastPromptUsage::load(state) else {
        return heuristic;
    };
    if snap.prompt_tokens == 0 || snap.transcript_len > conversation.len() {
        return heuristic;
    }
    let adjusted_base = if prunes.len() > snap.pruned_tool_results {
        let prefix = &conversation[..snap.transcript_len];
        let unpruned = crate::tokens::estimate_tokens(prefix);
        let pruned = estimate_tokens_with_prunes(prefix, prunes);
        snap.prompt_tokens
            .saturating_sub(unpruned.saturating_sub(pruned))
    } else {
        snap.prompt_tokens
    };
    let delta = estimate_tokens_with_prunes(&conversation[snap.transcript_len..], prunes);
    heuristic.max(adjusted_base.saturating_add(delta))
}

/// What the summarizer sees in place of a tool's image: the base64 belongs to the
/// raw transcript, and the summarizing model may not accept images at all.
const COMPACTED_IMAGE_NOTE: &str = "[Image from this tool result omitted during compaction; read the file again if it is still needed.]";

/// The plugin id under which compaction is activated (G30).
pub const COMPACT_PLUGIN_ID: &str = "compact";

/// The auxiliary Agent the Compact plugin runs for the Agent that enables it:
/// its configured compactor.
pub struct CompactAuxiliaryAgents;

impl awaken_runtime_contract::auxiliary_agents::AuxiliaryAgentDeclaration
    for CompactAuxiliaryAgents
{
    fn plugin_id(&self) -> &'static str {
        COMPACT_PLUGIN_ID
    }

    fn auxiliary_agents(
        &self,
        config: Option<&serde_json::Value>,
    ) -> Result<Vec<awaken_runtime_contract::auxiliary_agents::AuxiliaryAgentSelection>, String>
    {
        let config = config
            .map_or_else(
                || Ok(CompactConfig::default()),
                |value| serde_json::from_value::<CompactConfig>(value.clone()),
            )
            .map_err(|error| format!("invalid Compact configuration: {error}"))?;
        Ok(vec![
            awaken_runtime_contract::auxiliary_agents::AuxiliaryAgentSelection {
                agent_id: config.agent_id,
                default_agent_id: crate::agent::COMPACT_AGENT_ID,
            },
        ])
    }
}

/// Contributes the compaction hook. The host-backed [`CompactBackend`] is the
/// single labor boundary; without one the hook is inert.
pub struct CompactPlugin {
    config: CompactConfig,
    backend: Option<(String, Arc<dyn CompactBackend>)>,
}

impl CompactPlugin {
    pub fn new(config: CompactConfig) -> Self {
        Self {
            config,
            backend: None,
        }
    }

    /// Use the host's asynchronous compaction backend in this parent-Thread
    /// namespace.
    #[must_use]
    pub fn with_backend(
        mut self,
        scope: impl Into<String>,
        backend: Arc<dyn CompactBackend>,
    ) -> Self {
        self.backend = Some((scope.into(), backend));
        self
    }

    fn contribute(&self, config: CompactConfig) -> Contributions {
        let mut contributions = Contributions::new(COMPACT_PLUGIN_ID);
        contributions.declare_state_key(ContextMessages::KEY);
        contributions.declare_state_key(ContextWindow::KEY);
        contributions.declare_state_key(ToolResultPruneMap::KEY);
        contributions.register_hook(Arc::new(CompactHook {
            config,
            backend: self.backend.clone(),
        }));
        contributions
    }
}

impl Plugin for CompactPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest {
            id: COMPACT_PLUGIN_ID.into(),
            requires: Vec::new(),
            config_sections: vec![COMPACT_PLUGIN_ID.into()],
            bound: CapabilityBound {
                phase_hooks: vec![PhaseHookPoint::BeforeInference],
                state_keys: IdBound::Exact(vec![
                    ContextMessages::KEY.into(),
                    ContextWindow::KEY.into(),
                    ToolResultPruneMap::KEY.into(),
                ]),
                ..Default::default()
            },
        }
    }

    fn resolve(&self) -> Contributions {
        self.contribute(self.config.clone())
    }

    fn resolve_configured(
        &self,
        config: Option<&serde_json::Value>,
    ) -> Result<Contributions, PluginConfigError> {
        let config = match config {
            Some(value) => serde_json::from_value::<CompactConfig>(value.clone())
                .map_err(|e| PluginConfigError::new(COMPACT_PLUGIN_ID, e.to_string()))?,
            None => self.config.clone(),
        };
        Ok(self.contribute(config))
    }
}

/// The JSON Schema for the `compact` config section.
pub fn config_schema() -> serde_json::Value {
    crate::config::config_schema()
}

struct CompactHook {
    config: CompactConfig,
    backend: Option<(String, Arc<dyn CompactBackend>)>,
}

/// Fail-closed admission for a backend artifact. The backend is an accelerator,
/// never an authority: the plugin independently checks the exact scope, stable
/// content key, covered prefix, and nonblank result before context injection.
const fn artifact_is_usable(
    scope_matches: bool,
    key_matches: bool,
    coverage_matches: bool,
    covered_messages: usize,
    fold_to: usize,
    summary_nonempty: bool,
) -> bool {
    scope_matches
        && key_matches
        && coverage_matches
        && covered_messages <= fold_to
        && summary_nonempty
}

impl CompactHook {
    fn fold_to_with_tokens(
        &self,
        conversation: &[Message],
        estimated_tokens: u64,
    ) -> Option<usize> {
        // Config publication already derived the one effective token window.
        // Absent means there is no trigger basis; Runtime never invents a
        // message-count fallback or a second ratio.
        self.config.max_tokens.and_then(|max_tokens| {
            token_fold_point(
                estimated_tokens,
                max_tokens,
                conversation.len(),
                self.config.keep_last,
            )
        })
    }

    fn seed(&self, conversation: &[Message], fold_to: usize) -> Vec<Message> {
        let mut seed = conversation[..fold_to].to_vec();
        for message in &mut seed {
            elide_tool_result_images(&mut message.content, COMPACTED_IMAGE_NOTE);
        }
        let prompt = self
            .config
            .instructions
            .as_deref()
            .unwrap_or(SUMMARIZE_PROMPT);
        seed.push(Message::text(
            MessageId("compact-prompt".into()),
            Role::User,
            prompt,
        ));
        seed
    }

    fn request(&self, scope: &str, conversation: &[Message], fold_to: usize) -> CompactRequest {
        let seed = self.seed(conversation, fold_to);
        let key = format!(
            "compact-{}",
            content_fingerprint(&(scope, &self.config.agent_id, fold_to, &seed))
                .unwrap_or_default()
        );
        CompactRequest {
            agent_id: self.config.agent_id.clone(),
            scope: scope.to_string(),
            key,
            covered_messages: fold_to,
            seed,
        }
    }

    fn block(
        artifact: CompactArtifact,
        request: &CompactRequest,
        conversation: &[Message],
        fold_to: usize,
    ) -> Option<Vec<Message>> {
        if !artifact_is_usable(
            artifact.scope == request.scope,
            artifact.key == request.key,
            artifact.covered_messages == request.covered_messages,
            artifact.covered_messages,
            fold_to,
            !artifact.summary.trim().is_empty(),
        ) {
            return None;
        }
        let mut block = vec![Message::text(
            MessageId("compact-summary".into()),
            Role::System,
            format!("Summary of earlier conversation: {}", artifact.summary),
        )];
        // A soft-prefetched artifact may cover an earlier prefix. Preserve the
        // unsummarized bridge verbatim before the main windowed tail.
        block.extend_from_slice(&conversation[artifact.covered_messages..fold_to]);
        Some(block)
    }

    async fn compute(&self, conversation: &[Message], fold_to: usize) -> Option<Vec<Message>> {
        let (scope, backend) = self.backend.as_ref()?;
        if let Some(ready) = backend.latest_ready(scope, fold_to).await {
            // Validate the bound before slicing `conversation` to reconstruct
            // the stable key. An invalid cache row is discarded and the exact
            // hard request remains authoritative.
            if ready.covered_messages <= fold_to {
                let request = self.request(scope, conversation, ready.covered_messages);
                if let Some(block) = Self::block(ready, &request, conversation, fold_to) {
                    return Some(block);
                }
            }
        }
        let request = self.request(scope, conversation, fold_to);
        Self::block(
            backend.summarize(request.clone()).await?,
            &request,
            conversation,
            fold_to,
        )
    }
}

#[cfg(kani)]
mod artifact_verification {
    use super::*;

    /// @obligation compaction.artifact_identity_coverage_and_content_fail_closed
    /// @proof-input-debt tautology artifact_is_usable
    #[kani::proof]
    fn compaction_artifact_requires_exact_identity_coverage_and_content() {
        let scope_matches: bool = kani::any();
        let key_matches: bool = kani::any();
        let coverage_matches: bool = kani::any();
        let covered_messages: usize = kani::any();
        let fold_to: usize = kani::any();
        let summary_nonempty: bool = kani::any();
        assert_eq!(
            artifact_is_usable(
                scope_matches,
                key_matches,
                coverage_matches,
                covered_messages,
                fold_to,
                summary_nonempty,
            ),
            scope_matches
                && key_matches
                && coverage_matches
                && covered_messages <= fold_to
                && summary_nonempty,
        );
    }
}

#[async_trait]
impl PhaseHook for CompactHook {
    fn point(&self) -> PhaseHookPoint {
        PhaseHookPoint::BeforeInference
    }

    async fn on_phase(
        &self,
        ctx: &PhaseContext,
        conversation: &[Message],
        state: &Store,
    ) -> awaken_runtime_contract::execution::Result<HookReaction> {
        // Already evaluated this run (a later step or a resumed run replaying
        // committed state): the kernel injects any summary from `ContextMessages`,
        // so do not re-fold and do not re-stage the marker (emit-once per run).
        if ContextMessages::load_or_default(state).contains_key(COMPACT_PLUGIN_ID) {
            return Ok(HookReaction::default());
        }

        // Zero-LLM-token micro-compaction: prune bulky stale tool results in
        // request view before deciding whether expensive full LLM compaction
        // is still necessary. Freeze the prune map once per Run so multi-step
        // tool loops never trigger staged-state key conflicts and keep the
        // model's Prompt Cache prefix stable across steps.
        let existing_prunes = if self.config.micro_compact.is_some() {
            ToolResultPruneMap::load_or_default(state)
        } else {
            BTreeMap::new()
        };
        let mut effective_tokens = calibrated_tokens(conversation, &existing_prunes, state);
        let mut micro_state_cmds = Vec::new();
        if let Some(micro_cfg) = self.config.micro_compact.as_ref()
            && existing_prunes.is_empty()
        {
            let plan = crate::micro_compact::plan_micro_compact(
                conversation,
                effective_tokens,
                self.config.max_tokens,
                micro_cfg,
            );
            if !plan.replacements.is_empty() {
                effective_tokens = plan.estimated_tokens_after;
                micro_state_cmds.push(ToolResultPruneMap::write(&plan.replacements));
            }
        }

        let Some(fold_to) = self.fold_to_with_tokens(conversation, effective_tokens) else {
            // A soft prefetch is preparation only. It must not write the
            // hard-decision marker, otherwise a later step in this same Run can
            // never cross the hard threshold and consume the prepared artifact.
            if let Some((scope, backend)) = &self.backend
                && let Some(max_tokens) = self.config.max_tokens
                && let Some(prefetch_to) = prefetch_fold_point(
                    conversation.len(),
                    effective_tokens,
                    max_tokens,
                    self.config.prefetch_ratio,
                    self.config.keep_last,
                )
            {
                backend
                    .prefetch(self.request(scope, conversation, prefetch_to))
                    .await;
            }
            return Ok(HookReaction::state(micro_state_cmds));
        };
        Ok(match self.compute(conversation, fold_to).await {
            // A fold happened: record the summary under this producer in
            // `ContextMessages` (the kernel injects it request-only across steps and
            // a resumed run) *and* stage the durable, protocol-neutral marker the
            // adapter projects into the event.
            Some(block) => {
                micro_state_cmds.extend([
                    ContextMessages::write(&BTreeMap::from([(
                        COMPACT_PLUGIN_ID.to_string(),
                        block,
                    )])),
                    ContextWindow::write(&ContextWindowPlan::anchored(
                        self.config.keep_last,
                        conversation.len(),
                    )),
                    RunCompactionMarker::command(&ctx.run_id.0),
                ]);
                HookReaction::state(micro_state_cmds)
            }
            // The hard threshold fired but labor produced no admissible artifact:
            // record that exact hard attempt, so a later step does not start a
            // second compactor Run under the same parent Run.
            None => {
                micro_state_cmds.push(ContextMessages::write(&BTreeMap::from([(
                    COMPACT_PLUGIN_ID.to_string(),
                    Vec::new(),
                )])));
                HookReaction::state(micro_state_cmds)
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use awaken_agent_contract::agent::run::Id as RunId;
    use awaken_runtime_contract::plugin::PhaseKind;

    use super::*;

    fn convo(n: usize) -> Vec<Message> {
        (0..n)
            .map(|i| {
                Message::text(
                    MessageId(format!("m{i}")),
                    Role::User,
                    format!("message {i}"),
                )
            })
            .collect()
    }

    /// The request-only block a reaction wrote for this plugin, read back from the
    /// `ContextMessages` state the kernel injects (ADR-0055).
    fn injected(reaction: &HookReaction) -> Vec<Message> {
        let mut store = Store::new();
        for command in &reaction.state {
            store.apply(command);
        }
        ContextMessages::load_or_default(&store)
            .remove(COMPACT_PLUGIN_ID)
            .unwrap_or_default()
    }

    fn phase_ctx() -> PhaseContext {
        PhaseContext {
            run_id: RunId("r".into()),
            step: 0,
            kind: PhaseKind::BeforeInference {
                run_input: Default::default(),
            },
        }
    }

    struct FakeBackend {
        prefetched: std::sync::Mutex<Vec<CompactRequest>>,
        ready: std::sync::Mutex<Option<CompactArtifact>>,
        summarized: std::sync::Mutex<Vec<CompactRequest>>,
        hard_summary: std::sync::Mutex<Option<String>>,
        hard_scope: std::sync::Mutex<Option<String>>,
        hard_key: std::sync::Mutex<Option<String>>,
        hard_covered_messages: std::sync::Mutex<Option<usize>>,
    }

    #[async_trait]
    impl CompactBackend for FakeBackend {
        async fn prefetch(&self, request: CompactRequest) {
            self.prefetched.lock().unwrap().push(request);
        }

        async fn latest_ready(
            &self,
            _scope: &str,
            _at_most_messages: usize,
        ) -> Option<CompactArtifact> {
            // Deliberately return the configured artifact verbatim. Tests then
            // prove the plugin, not this fake, owns fail-closed admission.
            self.ready.lock().unwrap().clone()
        }

        async fn summarize(&self, request: CompactRequest) -> Option<CompactArtifact> {
            self.summarized.lock().unwrap().push(request.clone());
            Some(CompactArtifact {
                scope: self
                    .hard_scope
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or(request.scope),
                key: self.hard_key.lock().unwrap().clone().unwrap_or(request.key),
                covered_messages: self
                    .hard_covered_messages
                    .lock()
                    .unwrap()
                    .unwrap_or(request.covered_messages),
                summary: self.hard_summary.lock().unwrap().clone()?,
            })
        }
    }

    fn fake_backend(ready: Option<CompactArtifact>) -> Arc<FakeBackend> {
        Arc::new(FakeBackend {
            prefetched: std::sync::Mutex::new(Vec::new()),
            ready: std::sync::Mutex::new(ready),
            summarized: std::sync::Mutex::new(Vec::new()),
            hard_summary: std::sync::Mutex::new(Some("hard summary".into())),
            hard_scope: std::sync::Mutex::new(None),
            hard_key: std::sync::Mutex::new(None),
            hard_covered_messages: std::sync::Mutex::new(None),
        })
    }

    fn ready_artifact(
        config: &CompactConfig,
        scope: &str,
        conversation: &[Message],
        covered_messages: usize,
        summary: &str,
    ) -> CompactArtifact {
        let hook = CompactHook {
            config: config.clone(),
            backend: None,
        };
        let request = hook.request(scope, conversation, covered_messages);
        CompactArtifact {
            scope: request.scope,
            key: request.key,
            covered_messages,
            summary: summary.into(),
        }
    }

    fn msg(text: &str) -> Message {
        Message::text(MessageId("m".into()), Role::User, text)
    }

    #[test]
    fn estimate_tokens_is_content_length_over_four_floored() {
        // ~4 chars/token via integer floor division of summed text length.
        assert_eq!(estimate_tokens(&[]), 0, "no messages → 0 tokens");
        assert_eq!(estimate_tokens(&[msg("")]), 0);
        // Boundaries around a single 4-char token.
        assert_eq!(estimate_tokens(&[msg("abc")]), 0, "3/4 floors to 0");
        assert_eq!(estimate_tokens(&[msg("abcd")]), 1, "4/4 == 1");
        assert_eq!(estimate_tokens(&[msg("abcde")]), 1, "5/4 floors to 1");
        assert_eq!(estimate_tokens(&[msg("abcdefg")]), 1, "7/4 floors to 1");
        assert_eq!(estimate_tokens(&[msg("abcdefgh")]), 2, "8/4 == 2");
        // The estimate sums text across messages before dividing (6+6 = 12 → 3),
        // not per-message flooring (which would give 1+1 = 2).
        assert_eq!(estimate_tokens(&[msg("abcdef"), msg("ghijkl")]), 3);
    }

    #[test]
    fn estimate_tokens_counts_cjk_tool_use_inputs_and_matches_micro_compact_units() {
        // CJK: 1 non-ASCII char = 1 token (4 quarters), matching content_budget.rs.
        assert_eq!(estimate_tokens(&[msg("中文测试")]), 4);
        assert_eq!(estimate_tokens(&[msg("ab中文cd")]), 3);

        // Large ToolUse.input (e.g., `write` file body) must be counted, not 0.
        let large_write = Message::new(
            MessageId("a1".into()),
            Role::Assistant,
            vec![ContentBlock::tool_use(
                "call-w1",
                "write",
                serde_json::json!({
                    "file_path": "/tmp/app.rs",
                    "content": "a".repeat(8_000),
                }),
            )],
        );
        let write_tokens = estimate_tokens(&[large_write]);
        assert!(
            write_tokens >= 2_000,
            "8000-byte ToolUse input must contribute >= 2000 tokens, got {write_tokens}"
        );

        // Micro-compact reclamation over CJK tool result uses the exact same
        // quarter-token scale as estimate_tokens (zero 3x unit mismatch).
        let cjk_result = "汉".repeat(2_400); // 2,400 tokens
        let conv = vec![
            Message::new(
                MessageId("a-old".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "call-old",
                    "read",
                    serde_json::json!({"file_path": "/tmp/zh.md"}),
                )],
            ),
            Message::new(
                MessageId("t-old".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "call-old",
                    vec![ContentBlock::text(&cjk_result)],
                )],
            ),
            msg("tail"),
        ];
        let before = estimate_tokens(&conv);
        let plan = crate::micro_compact::plan_micro_compact(
            &conv,
            before,
            Some(2_000),
            &crate::MicroCompactConfig {
                enabled: true,
                trigger_ratio: 0.5,
                keep_recent_tool_results: 0,
                min_result_chars: 1_000,
                ..Default::default()
            },
        );
        assert_eq!(plan.replacements.len(), 1);
        let after_direct = estimate_tokens_with_prunes(&conv, &plan.replacements);
        assert!(
            plan.estimated_tokens_after.abs_diff(after_direct) <= 1,
            "micro_compact estimate ({}) and post-prune estimate ({}) must agree within 1 token",
            plan.estimated_tokens_after,
            after_direct
        );
        assert!(
            after_direct < 200,
            "pruning 2400-token CJK result must drop tokens below 200, got {after_direct}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn real_prompt_usage_calibrates_compaction_trigger_for_system_overhead() {
        use awaken_runtime_contract::plugin::LastPromptUsageSnapshot;

        // Transcript alone is tiny (~10 tokens), but real provider reported
        // 9_500 prompt_tokens on step 1 (e.g., large system prompt + tool schemas).
        let conversation = vec![msg("hello"), msg("world"), msg("latest turn")];
        let mut state = Store::new();
        state.apply(&LastPromptUsage::write(&LastPromptUsageSnapshot {
            prompt_tokens: 9_500,
            transcript_len: 2,
            pruned_tool_results: 0,
        }));

        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 1,
            max_tokens: Some(9_000),
            ..Default::default()
        })
        .with_backend("thread-cal", backend.clone());
        let hook = &plugin.resolve().phase_hooks[0];
        hook.on_phase(&phase_ctx(), &conversation, &state)
            .await
            .unwrap();
        assert!(
            !backend.summarized.lock().unwrap().is_empty(),
            "calibrated real prompt_tokens (9500) must trigger compaction at max_tokens=9000"
        );
    }

    #[test]
    fn estimate_tokens_covers_all_content_block_variants_and_calibration_boundaries() {
        use awaken_agent_contract::agent::content::{
            ContentBlock, DocumentSource, SearchResultCitations, SearchResultContent,
        };
        use awaken_runtime_contract::plugin::LastPromptUsageSnapshot;

        // Full ContentBlock partition: Document(Text vs Base64), SearchResult,
        // ToolReference, Thinking, Redacted, nested ToolUse JSON.
        let doc_text = Message::new(
            MessageId("d1".into()),
            Role::User,
            vec![ContentBlock::Document {
                source: DocumentSource::Text {
                    media_type: "text/plain".into(),
                    data: "文档内容测试".into(), // 6 CJK = 6 tokens
                },
                title: Some("abcd".into()),   // 1 token
                context: Some("efgh".into()), // 1 token
            }],
        );
        assert_eq!(estimate_tokens(&[doc_text]), 8);

        let doc_pdf = Message::new(
            MessageId("d2".into()),
            Role::User,
            vec![ContentBlock::Document {
                source: DocumentSource::Base64 {
                    media_type: "application/pdf".into(),
                    data: "A".repeat(100_000),
                },
                title: None,
                context: None,
            }],
        );
        assert_eq!(estimate_tokens(&[doc_pdf]), 4_000);

        let search = Message::new(
            MessageId("s1".into()),
            Role::Tool,
            vec![ContentBlock::SearchResult {
                source: "abcd".into(),
                title: "中文".into(),
                content: vec![SearchResultContent::text("efghijkl")],
                citations: SearchResultCitations { enabled: true },
            }],
        );
        assert_eq!(estimate_tokens(&[search]), 1 + 2 + 2);

        let misc = Message::new(
            MessageId("x1".into()),
            Role::Assistant,
            vec![
                ContentBlock::ToolReference {
                    tool_name: "abcd".into(),
                },
                ContentBlock::Thinking {
                    text: "思考".into(),
                    signature: None,
                },
                ContentBlock::Redacted,
            ],
        );
        assert_eq!(estimate_tokens(&[misc]), 1 + 2);

        // Calibration boundary matrix:
        let conv = vec![
            Message::new(
                MessageId("a1".into()),
                Role::Assistant,
                vec![ContentBlock::tool_use(
                    "c1",
                    "read",
                    serde_json::json!({"path": "a"}),
                )],
            ),
            Message::new(
                MessageId("t1".into()),
                Role::Tool,
                vec![ContentBlock::tool_result(
                    "c1",
                    vec![ContentBlock::text("汉".repeat(2_000))], // 2000 tokens
                )],
            ),
            msg("abcd"), // 1 token
        ];
        let empty = BTreeMap::new();

        // B1: prompt_tokens == 0 ignored -> heuristic
        let mut s_zero = Store::new();
        s_zero.apply(&LastPromptUsage::write(&LastPromptUsageSnapshot {
            prompt_tokens: 0,
            transcript_len: 2,
            pruned_tool_results: 0,
        }));
        assert_eq!(
            calibrated_tokens(&conv, &empty, &s_zero),
            estimate_tokens(&conv)
        );

        // B2: transcript_len > conversation.len() -> safe fallback to heuristic (no panic)
        let mut s_oob = Store::new();
        s_oob.apply(&LastPromptUsage::write(&LastPromptUsageSnapshot {
            prompt_tokens: 99_999,
            transcript_len: 10,
            pruned_tool_results: 0,
        }));
        assert_eq!(
            calibrated_tokens(&conv, &empty, &s_oob),
            estimate_tokens(&conv)
        );

        // B3: under-reporting mock provider (prompt_tokens=10 < heuristic~2005) -> keeps heuristic
        let mut s_low = Store::new();
        s_low.apply(&LastPromptUsage::write(&LastPromptUsageSnapshot {
            prompt_tokens: 10,
            transcript_len: 2,
            pruned_tool_results: 0,
        }));
        assert_eq!(
            calibrated_tokens(&conv, &empty, &s_low),
            estimate_tokens(&conv)
        );

        // B4: snapshot captured before micro-compact (pruned_tool_results=0) with 3000 overhead,
        // then c1 is pruned before next usage arrives -> subtracts prefix savings (~1990 tokens)
        // instead of rebounding to 5000!
        let mut s_pre_prune = Store::new();
        s_pre_prune.apply(&LastPromptUsage::write(&LastPromptUsageSnapshot {
            prompt_tokens: 5_000, // 2000 prefix + 3000 system overhead
            transcript_len: 2,
            pruned_tool_results: 0,
        }));
        let prunes = BTreeMap::from([("c1".to_owned(), "[cleared]".to_owned())]);
        let post_prune_calibrated = calibrated_tokens(&conv, &prunes, &s_pre_prune);
        assert!(
            (3_000..=3_020).contains(&post_prune_calibrated),
            "expected ~3003 tokens (3000 overhead + stub + tail), got {post_prune_calibrated}"
        );
    }

    fn tool_image(call: &str, data: &str) -> Message {
        Message::new(
            MessageId(format!("tool-{call}")),
            Role::Tool,
            vec![ContentBlock::tool_result(
                call,
                vec![
                    ContentBlock::text("abcd"),
                    ContentBlock::image_base64("image/png", data),
                ],
            )],
        )
    }

    #[test]
    fn estimate_tokens_counts_images_without_counting_their_base64() {
        // Cause/effect table: E1 an image in a tool result costs the flat image
        // estimate plus its text; E2 a directly attached image costs the same;
        // E3 the base64 length has no effect, since providers bill by pixels.
        let per_image = (IMAGE_ESTIMATE_CHARS / 4) as u64;
        assert_eq!(estimate_tokens(&[tool_image("c", "AA==")]), per_image + 1);
        assert_eq!(
            estimate_tokens(&[Message::new(
                MessageId("u".into()),
                Role::User,
                vec![ContentBlock::image_base64("image/png", "AA==")],
            )]),
            per_image
        );
        assert_eq!(
            estimate_tokens(&[tool_image("c", &"A".repeat(1_000_000))]),
            per_image + 1
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn images_alone_reach_the_token_trigger() {
        // Test design — Cause: a conversation whose only weight is tool images.
        // Effect: the trigger fires at the estimated cost of those images, and a
        // window one image wider does not fire. Before images were counted this
        // conversation estimated at a few tokens and would never compact.
        let conversation = vec![
            tool_image("c1", "AA=="),
            tool_image("c2", "AA=="),
            msg("tail"),
        ];
        for (window, fires) in [(8_000, true), (8_100, false)] {
            let backend = fake_backend(None);
            let plugin = CompactPlugin::new(CompactConfig {
                keep_last: 1,
                max_tokens: Some(window),
                ..Default::default()
            })
            .with_backend("thread-a", backend.clone());
            let hook = &plugin.resolve().phase_hooks[0];
            hook.on_phase(&phase_ctx(), &conversation, &Store::new())
                .await
                .unwrap();
            assert_eq!(
                !backend.summarized.lock().unwrap().is_empty(),
                fires,
                "window {window}"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_summarizer_receives_a_note_instead_of_old_tool_images() {
        // Test design — Causes: C1 an old tool result holds an image and text; C2
        // a newer tool result is inside keep_last; C3 the user attached an image.
        // Effects: E1 the summary seed holds the note and the text, never the
        // base64, with the tool_use_id pairing intact; E2 the seed key does not
        // change between attempts; E3 the committed conversation handed to the
        // hook keeps its image, so the raw transcript stays complete; E4 the
        // user's own image stays in the seed, because it is not tool output.
        let user_image = Message::new(
            MessageId("u".into()),
            Role::User,
            vec![ContentBlock::image_url("https://example.invalid/u.png")],
        );
        let conversation = vec![
            user_image.clone(),
            tool_image("old", "OLDBASE64"),
            tool_image("new", "NEWBASE64"),
        ];
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 1,
            max_tokens: Some(1),
            ..Default::default()
        })
        .with_backend("thread-a", backend.clone());
        let hook = &plugin.resolve().phase_hooks[0];
        hook.on_phase(&phase_ctx(), &conversation, &Store::new())
            .await
            .unwrap();

        let summarized = backend.summarized.lock().unwrap();
        let seed = &summarized[0].seed;
        let json = serde_json::to_string(seed).unwrap();
        assert!(!json.contains("OLDBASE64"), "E1 {json}");
        assert!(!json.contains("NEWBASE64"), "E1 keep_last is not folded");
        assert_eq!(
            seed[1].content,
            vec![ContentBlock::tool_result(
                "old",
                vec![
                    ContentBlock::text("abcd"),
                    ContentBlock::text(COMPACTED_IMAGE_NOTE),
                ],
            )],
            "E1"
        );
        assert_eq!(seed[0], user_image, "E4");
        assert_eq!(
            image_count(&conversation[1].content),
            1,
            "E3 the input transcript is not mutated"
        );
    }

    #[test]
    fn manifest_declares_the_hook_and_config_section() {
        let plugin = CompactPlugin::new(CompactConfig::default());
        let m = plugin.manifest();
        assert_eq!(m.bound.phase_hooks, vec![PhaseHookPoint::BeforeInference]);
        assert_eq!(m.config_sections, vec![COMPACT_PLUGIN_ID.to_string()]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn short_conversation_injects_nothing() {
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 8,
            max_tokens: Some(1_000),
            ..Default::default()
        })
        .with_backend("thread-a", backend.clone());
        let hook = &plugin.resolve().phase_hooks[0];
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(5), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert!(injected(&reaction).is_empty());
        assert!(backend.summarized.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn long_conversation_summarizes_the_older_slice() {
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        })
        .with_backend("thread-a", backend.clone());
        let hook = &plugin.resolve().phase_hooks[0];
        // 10 messages, keep_last 2 → summarize the first 8.
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert_eq!(backend.summarized.lock().unwrap()[0].seed.len(), 9); // 8 folded + prompt
        let block = injected(&reaction);
        assert_eq!(block.len(), 1);
        assert!(
            block[0]
                .text_content()
                .contains("Summary of earlier conversation: hard summary")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn soft_token_window_prefetches_without_blocking_or_marking_a_fold() {
        // Test design — Causes: conversation crosses only the soft prefetch
        // token window. Effects: one prefix is prefetched with no injected summary,
        // synchronous summarize call, or marker. Constraints/invariants: prefetch
        // is non-blocking and not a fold authority. Decision rule P1: soft-only=>
        // one prefetch request and zero committed fold effects.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(20),
            prefetch_ratio: 0.5,
            ..Default::default()
        })
        .with_backend("thread-a", backend.clone());
        let reaction = plugin.resolve().phase_hooks[0]
            .on_phase(&phase_ctx(), &convo(6), &Store::new())
            .await
            .expect("phase hook succeeds");

        assert!(injected(&reaction).is_empty());
        assert!(!RunCompactionMarker::is_recorded(&reaction.state, "r"));
        assert_eq!(backend.summarized.lock().unwrap().len(), 0);
        let prefetched = backend.prefetched.lock().unwrap();
        assert_eq!(prefetched.len(), 1);
        assert_eq!(prefetched[0].covered_messages, 4);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hard_fold_reuses_ready_prefix_and_bridges_every_uncovered_message() {
        // Test design — Causes: the hard token window is crossed with a ready cached
        // summary covering five messages. Effects: cache is reused and every
        // uncovered pre-tail message is bridged before the marker. Constraints/
        // invariants: no second summary is generated and message order is exact.
        // Decision rule H1: ready prefix=>summary+uncovered bridge+one marker.
        let config = CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        };
        let conversation = convo(10);
        let backend = fake_backend(Some(ready_artifact(
            &config,
            "thread-a",
            &conversation,
            5,
            "soft summary",
        )));
        let plugin = CompactPlugin::new(config).with_backend("thread-a", backend.clone());
        let reaction = plugin.resolve().phase_hooks[0]
            .on_phase(&phase_ctx(), &conversation, &Store::new())
            .await
            .expect("phase hook succeeds");

        let block = injected(&reaction);
        assert_eq!(block.len(), 4, "summary + messages 5..8 bridge");
        assert!(block[0].text_content().contains("soft summary"));
        assert_eq!(
            block[1..]
                .iter()
                .map(Message::text_content)
                .collect::<Vec<_>>(),
            ["message 5", "message 6", "message 7"]
        );
        assert_eq!(backend.summarized.lock().unwrap().len(), 0);
        assert!(RunCompactionMarker::is_recorded(&reaction.state, "r"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hard_cache_miss_awaits_the_exact_stable_request() {
        // Test design — Causes: hard token window is crossed and no prefix is cached.
        // Effects: the exact eight-message prefix is summarized, injected, and
        // marked. Constraints/invariants: one stable request owns the fold and
        // the retained tail is excluded. Decision rule H2: hard+miss=>one await,
        // one summary block, one run marker.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        })
        .with_backend("thread-a", backend.clone());
        let reaction = plugin.resolve().phase_hooks[0]
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");

        assert_eq!(injected(&reaction).len(), 1);
        let summarized = backend.summarized.lock().unwrap();
        assert_eq!(summarized.len(), 1);
        assert_eq!(summarized[0].covered_messages, 8);
        assert!(RunCompactionMarker::is_recorded(&reaction.state, "r"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_ready_artifact_is_discarded_before_exact_hard_resolution() {
        // Cause/effect decision table: C1 ready scope differs; C2 stable key
        // differs; C3 covered prefix exceeds the hard fold point. For each row,
        // E1 the cache row is never injected, E2 the exact hard request runs,
        // and E3 only that exact result authorizes the marker. Constraint: cache
        // readiness is acceleration evidence, never context authority.
        let config = CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        };
        let conversation = convo(10);
        for axis in ["scope", "key", "coverage"] {
            let mut artifact = ready_artifact(
                &config,
                "thread-a",
                &conversation,
                if axis == "coverage" { 9 } else { 5 },
                "must not be injected",
            );
            if axis == "scope" {
                artifact.scope = "thread-b".into();
            } else if axis == "key" {
                artifact.key = "wrong-content-key".into();
            }
            let backend = fake_backend(Some(artifact));
            let plugin =
                CompactPlugin::new(config.clone()).with_backend("thread-a", backend.clone());
            let reaction = plugin.resolve().phase_hooks[0]
                .on_phase(&phase_ctx(), &conversation, &Store::new())
                .await
                .expect("phase hook succeeds");

            assert_eq!(backend.summarized.lock().unwrap().len(), 1, "{axis}/E2");
            let block = injected(&reaction);
            assert_eq!(block.len(), 1, "{axis}/E1+E2");
            assert!(
                block[0].text_content().contains("hard summary"),
                "{axis}/E1"
            );
            assert!(
                RunCompactionMarker::is_recorded(&reaction.state, "r"),
                "{axis}/E3"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn invalid_hard_artifact_fails_closed_without_context_injection() {
        // Cause/effect decision table: H1 exact request returns another scope;
        // H2 another stable key; H3 another coverage boundary. Each row causes
        // E1 no injected summary, E2 no compaction marker, and E3 one recorded
        // failed hard attempt. Constraint: a backend result cannot widen or
        // substitute the request identity that authorized its labor.
        for axis in ["scope", "key", "coverage"] {
            let backend = fake_backend(None);
            match axis {
                "scope" => *backend.hard_scope.lock().unwrap() = Some("thread-b".into()),
                "key" => *backend.hard_key.lock().unwrap() = Some("wrong-content-key".into()),
                "coverage" => *backend.hard_covered_messages.lock().unwrap() = Some(7),
                _ => unreachable!(),
            }
            let plugin = CompactPlugin::new(CompactConfig {
                keep_last: 2,
                max_tokens: Some(1),
                ..Default::default()
            })
            .with_backend("thread-a", backend);
            let reaction = plugin.resolve().phase_hooks[0]
                .on_phase(&phase_ctx(), &convo(10), &Store::new())
                .await
                .expect("phase hook succeeds");

            assert!(injected(&reaction).is_empty(), "{axis}/E1");
            assert!(
                !RunCompactionMarker::is_recorded(&reaction.state, "r"),
                "{axis}/E2"
            );
            assert_eq!(reaction.state.len(), 1, "{axis}/E3");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_custom_instructions_config_overrides_the_compaction_prompt() {
        let default_backend = fake_backend(None);
        // With no override, the built-in summarize prompt is used.
        let default_plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        })
        .with_backend("thread-a", default_backend.clone());
        default_plugin.resolve().phase_hooks[0]
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert_eq!(
            default_backend.summarized.lock().unwrap()[0]
                .seed
                .last()
                .map(Message::text_content)
                .unwrap_or_default(),
            SUMMARIZE_PROMPT
        );

        // With an override, the per-agent instructions replace it verbatim.
        let custom = "Keep only the API endpoints mentioned.";
        let tuned_backend = fake_backend(None);
        let tuned_plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            instructions: Some(custom.to_string()),
            ..Default::default()
        })
        .with_backend("thread-a", tuned_backend.clone());
        tuned_plugin.resolve().phase_hooks[0]
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert_eq!(
            tuned_backend.summarized.lock().unwrap()[0]
                .seed
                .last()
                .map(Message::text_content)
                .unwrap_or_default(),
            custom
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_fold_stages_a_readable_compaction_marker() {
        // Test design — Causes: an eligible long conversation produces a summary.
        // Effects: summary, context window, and one readable Run marker are staged.
        // Constraints/invariants: the marker shares the same staged state as the
        // fold and is readable by the canonical helper. Decision rule M1:
        // successful fold=>three commands, marker=true, retained window=2.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        })
        .with_backend("thread-a", backend);
        let hook = &plugin.resolve().phase_hooks[0];
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        // The fold stages exactly one thread-scoped compaction marker, which the
        // read-back helper resolves to `true`.
        assert_eq!(reaction.state.len(), 3);
        assert!(RunCompactionMarker::is_recorded(&reaction.state, "r"));
        let mut state = Store::new();
        for command in &reaction.state {
            state.apply(command);
        }
        let window = ContextWindow::load(&state).unwrap();
        assert_eq!(window.keep_last_at(10), Some(2));
        assert_eq!(
            window.keep_last_at(13),
            Some(5),
            "the suffix grows with the transcript so the fold boundary stays fixed"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_short_conversation_stages_no_hard_decision() {
        // Test design — Causes: conversation remains below the hard token window.
        // Effects: no state or marker is staged. Constraints/invariants: a soft
        // observation cannot consume the later hard decision. Decision rule M2:
        // short input=>zero summary, marker, and hard-decision state.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 8,
            max_tokens: Some(1_000),
            ..Default::default()
        })
        .with_backend("thread-a", backend);
        let hook = &plugin.resolve().phase_hooks[0];
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(5), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert!(reaction.state.is_empty());
        assert!(!RunCompactionMarker::is_recorded(&reaction.state, "r"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_run_stages_the_fact_at_most_once() {
        // Test design — Causes: the same Run evaluates an eligible conversation
        // twice after applying its first staged state. Effects: the first call
        // folds; replay stages nothing. Constraints/invariants: compaction is
        // emit-once per Run. Decision rule I1: absent marker=>fold once;
        // recorded marker=>no messages and no state.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        })
        .with_backend("thread-a", backend);
        let hook = &plugin.resolve().phase_hooks[0];
        let mut state = Store::new();
        let first = hook
            .on_phase(&phase_ctx(), &convo(10), &state)
            .await
            .expect("phase hook succeeds");
        assert_eq!(
            first.state.len(),
            3,
            "summary block + context window + compaction marker"
        );
        assert!(RunCompactionMarker::is_recorded(&first.state, "r"));
        // A later step of the same run replays the summary but stages no new fact,
        // gated on the run-scoped compaction state applied here (ADR-0055).
        for command in &first.state {
            state.apply(command);
        }
        // The summary the first step staged is the block the kernel replays.
        assert_eq!(injected(&first).len(), 1, "the summary is in run state");
        let second = hook
            .on_phase(&phase_ctx(), &convo(10), &state)
            .await
            .expect("phase hook succeeds");
        assert!(second.state.is_empty(), "emit-once per run");
        assert!(second.messages.is_empty(), "a replay stages nothing new");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn frozen_token_window_triggers_the_fold() {
        // Test design — Cause: estimated tokens reach the sole publication-frozen
        // effective window. Effects: the older slice folds and records a marker.
        // Decision rule T1: token-at-or-over-window=>one fold.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            agent_id: crate::COMPACT_AGENT_ID.to_string(),
            agent_instructions: None,
            keep_last: 2,
            max_tokens: Some(10),
            prefetch_ratio: 0.75,
            instructions: None,
            micro_compact: None,
        })
        .with_backend("thread-a", backend);
        let hook = &plugin.resolve().phase_hooks[0];
        // 10 short messages exceed the 10-token effective window.
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert_eq!(
            injected(&reaction).len(),
            1,
            "the token budget folded the older slice"
        );
        assert!(RunCompactionMarker::is_recorded(&reaction.state, "r"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_wide_token_window_does_not_fold_a_small_conversation() {
        // Test design — Cause: token usage remains below the frozen window.
        // Effects: no summary and no marker are staged.
        // Constraints/invariants: configured capacity is not treated as usage.
        // Decision rule T2: token-under+count-under=>no fold effects.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            agent_id: crate::COMPACT_AGENT_ID.to_string(),
            agent_instructions: None,
            keep_last: 2,
            max_tokens: Some(1_000_000),
            prefetch_ratio: 0.75,
            instructions: None,
            micro_compact: None,
        })
        .with_backend("thread-a", backend);
        let hook = &plugin.resolve().phase_hooks[0];
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert!(injected(&reaction).is_empty());
        assert!(!RunCompactionMarker::is_recorded(&reaction.state, "r"));
    }

    #[test]
    fn resolve_configured_fails_closed_on_bad_config() {
        let plugin = CompactPlugin::new(CompactConfig::default());
        let bad = serde_json::json!({ "threshold": "many" });
        assert!(plugin.resolve_configured(Some(&bad)).is_err());
        assert!(plugin.resolve_configured(None).is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn without_a_backend_the_hook_is_inert() {
        // Test design — Causes: a long conversation reaches a hook with no
        // backend. Effects: it records only the failed hard attempt. Constraints/
        // invariants: absence cannot invoke a fallback labor path or mark a fold.
        // Decision rule A1: eligible+no backend=>no summary/marker.
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 2,
            max_tokens: Some(1),
            ..Default::default()
        });
        let hook = &plugin.resolve().phase_hooks[0];
        let reaction = hook
            .on_phase(&phase_ctx(), &convo(10), &Store::new())
            .await
            .expect("phase hook succeeds");
        assert!(injected(&reaction).is_empty());
        assert!(!RunCompactionMarker::is_recorded(&reaction.state, "r"));
        assert_eq!(
            reaction.state.len(),
            1,
            "only the no-fold ContextMessages entry is staged"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_blank_or_missing_backend_artifact_folds_nothing() {
        // Test design — Causes: the sole backend returns either blank content or
        // no artifact. Effects: each row records a failed hard attempt without a
        // summary or marker. Constraints/invariants: only nonblank successful
        // output can authorize a fold. Rules D1=blank and D2=missing both yield
        // the same side-effect-free no-fold projection.
        for summary in [Some("   \n\t ".to_string()), None] {
            let backend = fake_backend(None);
            *backend.hard_summary.lock().unwrap() = summary;
            let plugin = CompactPlugin::new(CompactConfig {
                keep_last: 2,
                max_tokens: Some(1),
                ..Default::default()
            })
            .with_backend("thread-a", backend);
            let hook = &plugin.resolve().phase_hooks[0];
            let reaction = hook
                .on_phase(&phase_ctx(), &convo(10), &Store::new())
                .await
                .expect("phase hook succeeds");
            assert!(injected(&reaction).is_empty(), "no summary block");
            assert!(
                !RunCompactionMarker::is_recorded(&reaction.state, "r"),
                "no marker"
            );
            assert_eq!(reaction.state.len(), 1, "only the no-fold entry");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_soft_prefetch_does_not_consume_the_later_hard_fold() {
        // Test design — Causes: C1 a Run first crosses only the soft threshold;
        // C2 its conversation later crosses the hard threshold. Effects: E1 C1
        // schedules prefetch without durable decision state; E2 C2 performs one
        // exact hard resolution and stages the fold. Decision rule G1=C1+C2=>
        // E1+E2. Constraint: an optimization cannot consume hard authority.
        let backend = fake_backend(None);
        let plugin = CompactPlugin::new(CompactConfig {
            keep_last: 8,
            max_tokens: Some(40),
            prefetch_ratio: 0.5,
            ..Default::default()
        })
        .with_backend("thread-a", backend.clone());
        let hook = &plugin.resolve().phase_hooks[0];
        let mut state = Store::new();
        // Ten short messages cross the 20-token soft threshold but not 40 hard.
        let first = hook
            .on_phase(&phase_ctx(), &convo(10), &state)
            .await
            .expect("phase hook succeeds");
        assert!(injected(&first).is_empty());
        assert!(!RunCompactionMarker::is_recorded(&first.state, "r"));
        assert!(first.state.is_empty(), "G1/E1");
        assert_eq!(backend.prefetched.lock().unwrap().len(), 1, "G1/E1");
        for command in &first.state {
            state.apply(command);
        }
        // Step 2: growth crosses the hard threshold and remains eligible.
        let second = hook
            .on_phase(&phase_ctx(), &convo(100), &state)
            .await
            .expect("phase hook succeeds");
        assert_eq!(backend.summarized.lock().unwrap().len(), 1, "G1/E2");
        assert!(RunCompactionMarker::is_recorded(&second.state, "r"));
        assert_eq!(injected(&second).len(), 1, "G1/E2");
    }

    #[test]
    fn compaction_marker_is_scoped_to_the_exact_run() {
        // Causes: C1 markers for Runs A and B share one Thread; C2 A is staged
        // twice by replay. Effects: E1 each exact Run remains observable; E2 an
        // unrelated Run remains absent. Decision rule R1=C1+C2=>E1+E2.
        // Constraints/invariants: marker membership is exact-Run scoped and
        // duplicate replay neither aliases nor creates another authority.
        let commands = vec![
            RunCompactionMarker::command("run-a"),
            RunCompactionMarker::command("run-b"),
            RunCompactionMarker::command("run-a"),
        ];
        assert!(
            RunCompactionMarker::is_recorded(&commands, "run-a"),
            "R1/E1"
        );
        assert!(
            RunCompactionMarker::is_recorded(&commands, "run-b"),
            "R1/E1"
        );
        assert!(
            !RunCompactionMarker::is_recorded(&commands, "run-c"),
            "R1/E2"
        );
    }

    #[test]
    fn compact_declares_its_configured_compactor() {
        // Causes: C1 configuration absent; C2 an explicit id; C3 malformed.
        // Effects: E1 the built-in compactor; E2 the explicit id; E3 rejected
        // naming the plugin.
        use awaken_runtime_contract::auxiliary_agents::AuxiliaryAgentDeclaration as _;
        let selected = CompactAuxiliaryAgents.auxiliary_agents(None).unwrap();
        assert_eq!(selected.len(), 1, "C1");
        assert_eq!(selected[0].agent_id, crate::COMPACT_AGENT_ID, "C1/E1");
        assert!(!selected[0].is_custom(), "C1/E1");
        let custom = CompactAuxiliaryAgents
            .auxiliary_agents(Some(&serde_json::json!({"agent_id": "summarizer"})))
            .unwrap();
        assert_eq!(custom[0].agent_id, "summarizer", "C2/E2");
        assert!(custom[0].is_custom(), "C2/E2");
        let error = CompactAuxiliaryAgents
            .auxiliary_agents(Some(&serde_json::json!({"keep_last": "many"})))
            .unwrap_err();
        assert!(
            error.starts_with("invalid Compact configuration: "),
            "C3 {error}"
        );
    }
}
