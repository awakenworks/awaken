// @formal entrypoint checkpoint.recovery_never_precedes_commit
// @formal entrypoint checkpoint.terminal_completion_clears_resume
// @formal entrypoint context.legacy_unanchored_window_never_drops_transcript
// @formal entrypoint context.window_anchor_preserves_complete_prefix_coverage
// @formal entrypoint runtime.max_token_continuation_requires_every_guard_and_exhaustion_never_succeeds
// @formal entrypoint sandbox.k8s_process_observation_requires_complete_exit
// @formal entrypoint session_execution.one_physical_attempt_per_thread
// @formal entrypoint tool_result.resume_receipt_is_atomic_with_ticket_consumption
// @formal evidence model_operation.coverage_commit_strictly_precedes_model_entry
//! The Agent step loop and its per-step orchestration.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
use awaken_agent_contract::resilience::{Classify, Disposition};

/// Fresh and activated resumes select the same publication-bounded model
/// without rewriting the immutable snapshot or its catalog identity.
pub(super) fn resolve_activation_snapshot(
    runtime: &Runtime,
    snapshot: &awaken_runtime_contract::ExecutableAgentSnapshot,
    model_ref_override: Option<&str>,
) -> Result<ResolvedRun> {
    let mut resolved = runtime.resolve(snapshot).map_err(map_resolver_error)?;
    if let Some(model_ref) = model_ref_override.filter(|model_ref| !model_ref.is_empty())
        && !resolved.spec.select_execution_model(model_ref)
    {
        return Err(Error::Execution(format!(
            "model override `{model_ref}` is outside the publication-pinned candidate set"
        )));
    }
    Ok(resolved)
}

pub(crate) async fn run_agent_loop(
    runtime: &Runtime,
    activation: RunActivation,
    context: RuntimeRunContext,
    continuation: ResumeContinuation,
) -> Result<RunState> {
    let run_id = activation.run_id.clone();
    let thread_id = activation.thread_id.clone();
    let fresh_run = context
        .reader
        .as_ref()
        .is_none_or(|reader| reader.run(&run_id).is_none());
    let committed_state = context
        .reader
        .as_ref()
        .map(|reader| reader.committed_state(&thread_id))
        .unwrap_or_default();
    let (mut store, recovery) =
        model_operation::recover_checkpoint(committed_state, &context, &run_id, &thread_id).await;
    let resume_checkpoint = match recovery? {
        model_operation::RecoveryObservation::Ready(checkpoint) => checkpoint,
        model_operation::RecoveryObservation::End(cause) => {
            let (_, fresh_input) =
                context.committed_history_and_fresh_input(&thread_id, activation.input);
            return finish(
                runtime,
                &context,
                &thread_id,
                run_id.clone(),
                RunStepResult::ended_with_messages(run_id, cause, fresh_input),
            )
            .await;
        }
    };
    let context = model_operation::narrow_recovered_context(&store, context, fresh_run)?;
    let resolved = resolve_activation_snapshot(
        runtime,
        &activation.snapshot,
        activation.model_ref_override.as_deref(),
    )?;

    let delegation_origin = activation.delegation_origin.clone();

    // Admission owns the input before any model-side capability is realized.
    // A cancellation or fail-closed plugin resolve still commits that accepted
    // input atomically with the terminal state, so recovery can prove the exact
    // request that produced the outcome instead of masking it as missing history.
    let run_input: std::sync::Arc<[Message]> = activation.input.clone().into();
    let (committed, fresh_input) =
        context.committed_history_and_fresh_input(&thread_id, activation.input);
    // A reclaimed physical attempt can re-enter this path after earlier steps
    // of the same Run were committed. Share the resume path's transcript-owned
    // step classifier so its new Message ids cannot alias those earlier steps.
    let step_base = awaken_agent_contract::agent::message::next_assistant_step(&committed, &run_id);
    let normalized = normalized_model_input(
        &context,
        committed,
        &run_id,
        &thread_id,
        &activation.snapshot.fingerprint.0,
        &activation.snapshot.resolved_spec.instructions,
    );
    let mut transcript = normalized.durable_input;
    let context = RuntimeRunContext {
        request_context: normalized.request_context,
        ..context
    };

    // Cancellation observed before any model call: commit a terminal Cancelled
    // outcome instead of starting work. The terminal boundary admits that commit
    // only when the cancellation ends the Run; an authority-loss cause abandons
    // the attempt there with no commit (`RuntimeRunContext::admit_terminal_commit`).
    if context.is_cancelled() {
        let step =
            RunStepResult::ended_with_messages(run_id.clone(), EndCause::Cancelled, fresh_input);
        return finish(runtime, &context, &thread_id, run_id, step).await;
    }

    // Merge the active plugins under their capability bounds; a violation fails
    // the run closed before any model call (G30).
    let env = match runtime.resolve_plugin_env_with(&resolved.spec, &context.session_plugins) {
        Ok(env) => env,
        Err(error) => {
            tracing::warn!(
                run_id = %run_id.0,
                thread_id = %thread_id.0,
                error = %error,
                "run plugin environment violates its declared capability boundary"
            );
            let step = RunStepResult::ended_with_messages(
                run_id.clone(),
                EndCause::Error(Failure::CapabilityBound),
                fresh_input,
            );
            return finish(runtime, &context, &thread_id, run_id, step).await;
        }
    };

    // The marker describes the complete execution surface for the entire
    // durable Run, not merely the Worker that first wrote it. A later attempt
    // must therefore fail before any effect if deployment/runtime resolution
    // would widen that surface. Authored or Session plugins are excluded even
    // when their current contribution happens to be empty: a live capability
    // refresh must never add a tool or hook behind an older closed profile.
    let callbacks_bound = context.terminal_observers.is_empty()
        && context
            .model_content_materializer
            .as_ref()
            .is_none_or(|materializer| materializer.process_bound())
        && context
            .model_request_gate
            .as_ref()
            .is_none_or(|gate| gate.process_bound());
    let model_only_surface = callbacks_bound
        && resolved.spec.tool_descriptors.is_empty()
        && resolved.spec.plugin_ids.is_empty()
        && context.session_plugins.is_empty()
        && env.is_model_only_execution_surface();
    let installed_coverage = ActiveNativeAttemptCoverage::load(&store)
        .map_err(|error| Error::Commit(format!("Native attempt coverage is invalid: {error}")))?;
    if installed_coverage == NativeAttemptCoverage::ModelOnlyV1 && !model_only_surface {
        return Err(Error::Execution(
            "recovered Native attempt execution surface exceeds its durable coverage".into(),
        ));
    }
    // A delegated Run may share its parent's Sandbox. Closing that entire
    // process domain cannot attest exclusive child ownership.
    let journalled_surface = delegation_origin.is_none()
        && callbacks_bound
        && env.is_journalled_execution_surface()
        && runtime.gate().is_none_or(|gate| gate.process_bound())
        && context
            .tool_permission_policy
            .as_ref()
            .is_none_or(|policy| policy.process_bound())
        && context.provider_server_tools.is_empty()
        && resolved
            .spec
            .tool_descriptors
            .iter()
            .all(|tool| tool.provider_server_tool.is_none());
    if installed_coverage == NativeAttemptCoverage::JournalledV1 && !journalled_surface {
        return Err(Error::Execution(
            "recovered Native execution exceeds its journalled coverage".into(),
        ));
    }

    emit(&context, &run_id, AgentEvent::Fact(Fact::RunStarted)).await;

    // A fresh run continues the thread's conversation: seed the transcript with
    // the committed history (when a reader is wired), then this run's input —
    // but only the input NOT already in that history. A reclaimed run re-executes
    // from its activation, yet its input was committed as the first step delta by
    // the prior attempt, so it is already present: appending it again would both
    // show the model the input twice AND re-commit it (the durable accumulator's
    // watermark resets per attempt, so it cannot tell). Keyed on the stable
    // message id, a fresh run's uncommitted input passes through unchanged while a
    // reclaimed or redelivered input is dropped — input delivery is idempotent.
    transcript.extend(fresh_input.iter().cloned());
    // Publish the narrow crash-recovery coverage fact in the first Running
    // commit, before any phase hook or model invocation. A recovered/legacy Run
    // may never gain this marker after effects could already have happened.
    // Journalled tool-bearing Runs record each effect domain before entry;
    // unqualified callbacks and delegated/shared Sandbox Runs remain opaque.
    let seed_state = initial_run_state(
        fresh_run,
        context.reader.is_some(),
        model_only_surface,
        journalled_surface,
        &context,
        &mut store,
    )?;
    if continuation == ResumeContinuation::ToolBatch {
        return drive_tool_batch(
            runtime,
            &resolved,
            &env,
            &run_id,
            &thread_id,
            delegation_origin.as_ref(),
            &context,
            StepLedger::new(transcript, fresh_input, seed_state, Vec::new()),
            store,
        )
        .await;
    }
    let step_result = drive(
        runtime,
        &resolved,
        &env,
        &run_id,
        &thread_id,
        &context,
        delegation_origin.as_ref(),
        StepLedger::new(transcript, fresh_input, seed_state, Vec::new()),
        run_input,
        step_base,
        store,
        resume_checkpoint,
    )
    .await?;
    finalize(runtime, &context, &thread_id, run_id, step_result).await
}

/// Seed the original first Running commit. Direct SDK callers may supply only
/// the commit port; their activation input must still be recorded. Native crash
/// coverage continues to require positive fresh-history evidence. A reader that
/// already retains this Run never backfills either fact.
fn initial_run_state(
    fresh: bool,
    has_reader: bool,
    model_only: bool,
    journalled: bool,
    context: &RuntimeRunContext,
    store: &mut Store,
) -> Result<Vec<StateCommand>> {
    let mut state = Vec::new();
    if fresh && has_reader && (model_only || journalled) {
        state.push(ActiveNativeAttemptCoverage::write(&if model_only {
            NativeAttemptCoverage::ModelOnlyV1
        } else {
            NativeAttemptCoverage::JournalledV1
        }));
    }
    awaken_runtime_contract::permission::RunToolCapability::stage(
        store,
        &mut state,
        context.tool_capability_narrowing,
        fresh,
    )
    .map_err(|error| Error::Commit(error.to_string()))?;
    Ok(state)
}

/// Tracks the active plugins' live tool-face version and lazily re-resolves the
/// execution environment when it changes (e.g. an MCP server firing
/// `tools/list_changed`). A static run keeps `last_version` fixed and never
/// re-resolves, so it is zero-overhead; a failed re-resolution keeps the prior
/// environment rather than aborting the run.
struct LiveEnv {
    resolved: Option<ResolvedExecutionEnv>,
    last_version: Option<u64>,
}

impl LiveEnv {
    fn new() -> Self {
        Self {
            resolved: None,
            last_version: None,
        }
    }

    /// The environment to use this step: the freshly re-resolved one if the live
    /// version advanced (best-effort), else `base`.
    fn current<'a>(
        &'a mut self,
        runtime: &Runtime,
        resolved: &ResolvedRun,
        session_plugins: &[std::sync::Arc<dyn awaken_runtime_contract::plugin::Plugin>],
        base: &'a ResolvedExecutionEnv,
    ) -> &'a ResolvedExecutionEnv {
        let version = runtime.active_live_version_with(&resolved.spec.plugin_ids, session_plugins);
        if version != self.last_version
            && let Ok(refreshed) = runtime.resolve_plugin_env_with(&resolved.spec, session_plugins)
        {
            self.resolved = Some(refreshed);
            self.last_version = version;
        }
        self.resolved.as_ref().unwrap_or(base)
    }
}

/// Run one step's inference to a final response, applying two in-place recoveries
/// before yielding. A `MaxTokens`-truncated text-only step is continued in place:
/// the partial is committed as its own assistant message, a continuation prompt
/// follows it, and inference reruns on the grown transcript — up to a per-step
/// budget, after which the outer loop commits the last partial and ends with an
/// explicit incomplete-output inference failure. A truncated step still carrying
/// tool calls skips recovery: those calls must be answered by tool results, not
/// another assistant step. On a clean pre-commit failure (no partial committed
/// this step) with a candidate remaining, it fails over to the next pool model;
/// the breaker inside `infer_with_retry` keys on `request.model_binding`, so a
/// failed-over model tracks its own circuit and usage. A failure after a committed
/// partial is terminal here — mid-stream recovery is the StreamCheckpoint/resume
/// path, not a switch to a different model (which would double-generate).
#[allow(clippy::too_many_arguments)]
fn infer_step<'a>(
    llm: &'a std::sync::Arc<dyn awaken_runtime_contract::llm::LlmExecutor>,
    runtime: &'a Runtime,
    resolved: &'a ResolvedRun,
    env: &'a ResolvedExecutionEnv,
    run_id: &'a RunId,
    thread_id: &'a ThreadId,
    source_step: usize,
    ledger: &'a mut StepLedger,
    store: &'a mut Store,
    prelude: &'a [Message],
    discovery: &'a ToolDiscoveryState,
    checkpoint_ref: Option<&'a CheckpointCtx<'a>>,
    step_resume: Option<StreamCheckpoint>,
    context: &'a RuntimeRunContext,
    context_window: Option<usize>,
    final_step: bool,
) -> PhaseFuture<'a, std::result::Result<InferStepOutcome, awaken_runtime_contract::llm::Error>> {
    // A step phase of the heap-owned loop (see `PhaseFuture`).
    Box::pin(infer_step_attempts(
        llm,
        runtime,
        resolved,
        env,
        run_id,
        thread_id,
        source_step,
        ledger,
        store,
        prelude,
        discovery,
        checkpoint_ref,
        step_resume,
        context,
        context_window,
        final_step,
    ))
}

#[allow(clippy::too_many_arguments)]
async fn infer_step_attempts(
    llm: &std::sync::Arc<dyn awaken_runtime_contract::llm::LlmExecutor>,
    runtime: &Runtime,
    resolved: &ResolvedRun,
    env: &ResolvedExecutionEnv,
    run_id: &RunId,
    thread_id: &ThreadId,
    source_step: usize,
    ledger: &mut StepLedger,
    store: &mut Store,
    prelude: &[Message],
    discovery: &ToolDiscoveryState,
    checkpoint_ref: Option<&CheckpointCtx<'_>>,
    step_resume: Option<StreamCheckpoint>,
    context: &RuntimeRunContext,
    context_window: Option<usize>,
    final_step: bool,
) -> std::result::Result<InferStepOutcome, awaken_runtime_contract::llm::Error> {
    let mut truncation_retries = 0;
    // Model-pool failover: the ordered candidate bindings (primary first, then
    // any pool fallbacks). Single-model agents yield exactly one, so this is a
    // no-op for them. `cand_idx` advances only on a clean pre-commit failure.
    let candidates = resolved.spec.candidate_bindings();
    let mut cand_idx = 0usize;
    let mut pending_resume = step_resume;
    loop {
        // A completed MODEL receipt cannot clear an inline child's veto. Check
        // before materialization/admission too: neither another provider request
        // nor a quota pause may hide outstanding work from this same attempt.
        if !context.physical_quiescence.permits_execution() {
            break Ok(InferStepOutcome::Indeterminate);
        }
        let mut request = build_chat_request_checked(
            &resolved.spec,
            prelude,
            &ledger.transcript,
            &env.dynamic_descriptors(),
            discovery,
            context.tool_capability_narrowing
                == awaken_runtime_contract::permission::ToolCapabilityNarrowing::Configured,
        )?;
        let prune_map = awaken_runtime_contract::plugin::ToolResultPruneMap::load_or_default(store);
        if !prune_map.is_empty() {
            apply_micro_compact_pruning(&mut request.messages, &prune_map);
        }
        if final_step {
            // `max_steps` is a runaway bound, but a run that spends its last
            // allowance on another tool call cannot report the evidence it has
            // already gathered. Reserve the last inference for a natural final
            // response and make the boundary explicit without mutating the
            // durable transcript. Keep configured tool schemas visible so a
            // non-compliant provider still serializes any attempted call through
            // the one typed protocol; the boundary below rejects that call as
            // MaxSteps without executing it.
            request.messages.push(ChatMessage {
                role: Role::System,
                content: vec![ContentBlock::text(
                    "This is the final inference step. NO TOOLS ALLOWED — do NOT emit any tool call even if requested. Reply directly without tool calls, obey the output contract (raw JSON only without markdown fences when JSON is required), and report any incomplete check or blocker.",
                )],
            });
        }
        if let Some(keep_last) = context_window {
            // Compaction supplied complete prefix coverage in `prelude` (summary
            // plus any bridge). Protect that request-only prefix and window only
            // the parent transcript tail.
            let protected = usize::from(!resolved.spec.instructions.is_empty()) + prelude.len();
            let transcript = request.messages.split_off(protected);
            let transcript =
                apply_context_policy(&ContextPolicy::KeepLast { keep_last }, transcript);
            request.messages.extend(transcript);
        }
        request.model_binding = candidates[cand_idx].clone();
        let Some(request) = inference::materialize_model_input(context, request).await? else {
            break Ok(InferStepOutcome::Indeterminate);
        };
        match inference::admit_model_request(context, run_id, thread_id).await? {
            None => break Ok(InferStepOutcome::Indeterminate),
            Some(ModelRequestAdmission::Pause(reason)) => {
                break Ok(InferStepOutcome::Await(reason));
            }
            Some(ModelRequestAdmission::Admit) => {}
        }
        // One stable response coordinate per model response. A MaxTokens
        // continuation constructs a fresh sink on the next loop iteration, so
        // its preview cannot be merged into the partial Message that just
        // committed.
        let delta_sink = StreamDeltaSink {
            context,
            run_id,
            thread_id,
            step: source_step,
            response: truncation_retries,
        };
        let mut journal = super::model_operation::ModelOperationJournal::new(
            ledger, store, context, thread_id, run_id,
        );
        let observed_input = request.messages.clone();
        let call_controls = awaken_runtime_contract::llm::InferenceCallControls {
            response_format: resolved.spec.plugin_config.response_format().cloned(),
            prompt_cache: resolved.spec.plugin_config.prompt_cache(),
        };
        let observed = awaken_runtime_contract::llm::scope_inference_call_controls(
            call_controls,
            infer_with_retry_observed(
                llm,
                request,
                runtime.retry_policy(),
                runtime.circuit_breaker(),
                &delta_sink,
                checkpoint_ref,
                pending_resume.take(),
                &context.capture.decision,
                context.content_sink(),
                runtime.metrics(),
                context.ownership.as_deref(),
                Some(&mut journal),
            ),
        )
        .await;
        let observed = match observed {
            Ok(observed) => observed,
            Err(error) => {
                // A terminal Run cannot coexist with a resumable checkpoint.
                // Reuse the existing fail-closed commit path so this storage
                // failure cannot become provider retry/failover/tolerance.
                break Ok(InferStepOutcome::EvidenceUnavailable(error.to_string()));
            }
        };
        if context.is_cancelled() {
            break Err(awaken_runtime_contract::llm::Error::Cancelled(
                "model observation cancelled".into(),
            ));
        }
        if journal.failed() {
            // A failed start/return receipt must not become model-pool failover
            // or a provider retry. Preserve the unknown durable prefix.
            break Ok(InferStepOutcome::EvidenceUnavailable(
                observed
                    .result
                    .expect_err("journal failures stop inference")
                    .to_string(),
            ));
        }
        // The audit vector shares the existing ThreadCommit watermarks with
        // messages and state. Gate pauses return before this seam and therefore
        // stage no model observation.
        let mut audit: awaken_agent_contract::audit::draft::Draft =
            RunEvent::ModelRequestCompleted(observed.observation).into();
        // This response coordinate is already carried by the live SDK
        // observation. Keep it as derived projection evidence in the audit.
        audit.payload["preview_response"] = serde_json::json!([source_step, truncation_retries]);
        ledger.audit.push(audit);
        if !context.physical_quiescence.permits_execution() {
            // A timeout is a local observation, not a terminal provider receipt.
            // Bypass both model-pool failover and outer failure tolerance.
            break Ok(InferStepOutcome::Indeterminate);
        }
        match observed.result {
            Ok(response) => {
                if let Err(error) = run_phase_hooks(
                    env,
                    context,
                    run_id,
                    source_step,
                    PhaseKind::AfterInference,
                    store,
                    ledger,
                    Some(&observed_input),
                )
                .await
                {
                    break Ok(InferStepOutcome::PhaseFailed(error));
                }
                if response.stop_reason.is_some_and(|reason| {
                    reason.admits_continuation(
                        !response.output.tool_calls().is_empty(),
                        !response.output.text_content().is_empty()
                            || response.output.has_reasoning(),
                        truncation_retries,
                        runtime.max_continuation_retries(),
                    )
                }) {
                    if let Some(step_usage) = response.usage {
                        fold_thread_usage(
                            store,
                            &mut ledger.staged_state,
                            "thread usage state drifted; skipping continuation record",
                            |usage| usage.record(candidates[cand_idx].identity().1, step_usage),
                        );
                    }
                    let partial = truncated_assistant_message(
                        run_id,
                        source_step,
                        truncation_retries,
                        response.output.blocks,
                    );
                    ledger.push_message(partial);
                    let prompt = continuation_message(run_id, source_step, truncation_retries);
                    ledger.push_message(prompt);
                    // The next loop iteration is another logical model request.
                    // Commit this response's usage and transcript first so the
                    // owning Session gate observes the exact cumulative truth.
                    if context.commit.is_some() && ledger.has_uncommitted() {
                        ledger
                            .commit_delta(context, thread_id, run_id)
                            .await
                            .map_err(|error| {
                                awaken_runtime_contract::llm::Error::Provider(error.to_string())
                            })?;
                    }
                    truncation_retries += 1;
                    continue;
                }
                break Ok(InferStepOutcome::Response {
                    response,
                    model_ref: candidates[cand_idx].identity().1.to_owned(),
                });
            }
            Err(err) => {
                if !matches!(err.disposition(), Disposition::StopRouting)
                    && truncation_retries == 0
                    && cand_idx + 1 < candidates.len()
                {
                    cand_idx += 1;
                    // A resume checkpoint belongs to the prior model's stream;
                    // a fresh candidate starts clean.
                    pending_resume = None;
                    continue;
                }
                break Err(err);
            }
        }
    }
}

enum InferStepOutcome {
    PhaseFailed(Error),
    EvidenceUnavailable(String),
    Indeterminate,
    Response {
        response: ChatResponse,
        model_ref: String,
    },
    Await(PauseReason),
}

/// Run the model/tool loop over a prepared transcript. Shared by fresh execution
/// and resume; the caller seeds the transcript, the already-produced messages,
/// and any state the resume itself staged (`seed_state`).
// The agent-invocation span in OTel GenAI terms: this is the reasoning loop that
// drives one agent run to completion, so it carries `gen_ai.operation.name =
// "invoke_agent"` and parents the `chat` / `execute_tool` spans. `SpanKind::Internal`;
// `gen_ai.provider.name` is the neutral `awaken` (G22). Awaken run/thread ids ride
// alongside as `awaken.*` extensions.
#[allow(clippy::too_many_arguments)]
pub(super) fn drive<'a>(
    runtime: &'a Runtime,
    resolved: &'a ResolvedRun,
    env: &'a ResolvedExecutionEnv,
    run_id: &'a RunId,
    thread_id: &'a ThreadId,
    context: &'a RuntimeRunContext,
    delegation_origin: Option<&'a DelegationOrigin>,
    ledger: StepLedger,
    run_input: std::sync::Arc<[Message]>,
    step_base: usize,
    store: Store,
    resume_checkpoint: Option<StreamCheckpoint>,
) -> PhaseFuture<'a, Result<RunStepResult>> {
    use tracing::Instrument as _;
    // The span is attached to the heap-owned loop itself, so no instrument
    // wrapper frame embeds the loop's state between its caller and its body.
    let span = tracing::info_span!(
        "invoke_agent",
        otel.kind = "internal",
        gen_ai.operation.name = "invoke_agent",
        gen_ai.provider.name = "awaken",
        gen_ai.conversation.id = %thread_id.0,
        awaken.run.id = %run_id.0,
        awaken.thread.id = %thread_id.0,
    );
    Box::pin(
        drive_steps(
            runtime,
            resolved,
            env,
            run_id,
            thread_id,
            context,
            delegation_origin,
            ledger,
            run_input,
            step_base,
            store,
            resume_checkpoint,
        )
        .instrument(span),
    )
}

#[allow(clippy::too_many_arguments)]
async fn drive_steps(
    runtime: &Runtime,
    resolved: &ResolvedRun,
    env: &ResolvedExecutionEnv,
    run_id: &RunId,
    thread_id: &ThreadId,
    context: &RuntimeRunContext,
    delegation_origin: Option<&DelegationOrigin>,
    mut ledger: StepLedger,
    run_input: std::sync::Arc<[Message]>,
    step_base: usize,
    mut store: Store,
    mut resume_checkpoint: Option<StreamCheckpoint>,
) -> Result<RunStepResult> {
    // The per-run model executor (ADR-0004) wins over the runtime's bound default:
    // the host resolves the run's model ref to an executor for this attempt and
    // injects it here, so a database-less worker runs the run's own configured model
    // without a local provider credential. The runtime only uses the executor — it
    // never learns how the model is reached. Absent → the runtime's session-resolved
    // executor.
    let llm = context
        .model_executor
        .clone()
        .or_else(|| runtime.llm().cloned())
        .ok_or(crate::ConfigurationError::MissingModelProvider)?;

    // `ledger` is the attempt's durable-progress accumulator; it owns the
    // step-commit watermark invariant, so only the tail beyond a watermark is
    // ever returned or re-committed. A resumed attempt hands over the ledger it
    // already committed through instead of restarting its watermarks.
    // The loop's terminal decision. It stays `None` only if the loop runs to its
    // step ceiling, which is itself an end (`MaxSteps`).
    let mut disposition: Option<RunDisposition> = None;
    // Durable interrupted-stream checkpoints (Phase 3), when a store is wired.
    // A checkpoint validated once at the entry boundary is applied to
    // this drive's first step — the only step that can be resuming, since
    // per-step commit means at most one step was ever in flight.
    let checkpoint_ctx = context
        .stream_checkpoint
        .as_ref()
        .map(|store| CheckpointCtx {
            store: store.as_ref(),
            run_id: run_id.0.clone(),
            thread_id: thread_id.0.clone(),
            model: resolved.spec.model_binding.identity().1.to_owned(),
        });

    // How many times a run-end guard has steered this run. It is both the
    // guard's iteration signal and the runtime's run-scoped continuation count;
    // `max_steps` remains the hard runaway backstop, since each steer costs a step.
    // Recovered from the committed transcript by counting this run's own steer
    // feedback messages, so the count (and thus the guard's budget) survives a
    // await/resume mid-loop rather than restarting at zero.
    // Recover the run's forced-continuation count from committed truth: the steer
    // messages already in the transcript. The id type classifies its own kind, so
    // the loop reads a fact rather than matching an id-string convention by hand.
    let mut forced_continuations = ledger
        .transcript
        .iter()
        .filter(|message| message.id.is_steer_of(run_id))
        .count();

    // The agent's configured ceiling guards against a non-terminating tool cycle;
    // a natural-end text step ends the loop earlier. A plugin whose tool set is
    // dynamic (e.g. an MCP server firing `tools/list_changed`) advances its
    // `live_version`; `live_env` re-resolves the environment at the step boundary
    // when it changes, and is zero-overhead for static runs.
    let mut live_env = LiveEnv::new();
    // Deferred tools (ADR-0053) the model has discovered via `tool_search` this run, by
    // canonical id: once revealed, a tool's full schema is sent on subsequent steps.
    let mut discovery =
        ToolDiscoveryStateKey::load(&store).map_err(|error| Error::Execution(error.to_string()))?;

    if let Some(reached) = recover_tool_phase(
        runtime,
        context,
        delegation_origin,
        resolved,
        env,
        run_id,
        thread_id,
        &mut ledger,
        &mut store,
        &mut discovery,
    )
    .await?
    {
        return Ok(ledger.into_step_result(reached));
    }

    let run_started = awaken_time::mono::now();
    let run_budget = resolved
        .spec
        .plugin_config
        .run_budget()
        .tighten(awaken_runtime_contract::agent_bindings::current_run_budget());
    let usage_baseline = ThreadUsageKey::load(&store)
        .ok()
        .map(|u| u.total())
        .unwrap_or_default();
    let run_tokens_used = |store: &Store| -> u64 {
        let current = ThreadUsageKey::load(store)
            .ok()
            .map(|u| u.total())
            .unwrap_or_default();
        current
            .prompt_tokens
            .saturating_sub(usage_baseline.prompt_tokens)
            .saturating_add(
                current
                    .completion_tokens
                    .saturating_sub(usage_baseline.completion_tokens),
            )
    };
    let mut run_tool_calls_used: usize = 0;

    for step in (0..).take_while(|step| {
        resolved
            .spec
            .max_steps
            .is_none_or(|limit| step_base + *step < limit)
    }) {
        // One logical coordinate owns model evidence, Messages and ToolBatch
        // operations across resume/reclaim. `step` is only this drive's budget
        // ordinal; restarting it must not restart durable effect identities.
        let source_step = step_base + step;
        // Step-boundary incremental commit: everything the completed steps
        // staged — messages, state, audit — becomes durable under a `Running`
        // fact before the next inference. A crash then loses at most the step
        // in flight, and readers see committed progress mid-run. The staged
        // batch is validated cumulatively (the tail alone could hide an
        // exclusive-key conflict with an already-committed step); a conflict
        // ends the run as `finalize` would, except steps committed while the
        // batch was still valid stay committed. Without a coordinator the
        // block is inert and the whole batch rides `finalize`, as before.
        if !ledger.commit_if_dirty(context, thread_id, run_id).await? {
            disposition = Some(RunDisposition::ended(
                run_id.clone(),
                EndCause::Error(Failure::StateConflict),
            ));
            break;
        }

        if context.is_cancelled() {
            disposition = Some(RunDisposition::ended(run_id.clone(), EndCause::Cancelled));
            break;
        }

        if !run_budget.is_unlimited()
            && let Some(reason) = run_budget
                .check_wall_time(run_started.elapsed())
                .or_else(|| run_budget.check_tokens(run_tokens_used(&store)))
        {
            disposition = Some(RunDisposition::ended(
                run_id.clone(),
                EndCause::Stopped(reason),
            ));
            break;
        }

        // Completed steps were committed above. The new durable observation
        // cannot drain the old best-effort inbox or reopen a completed tool.
        if let StepBoundary::Await(reason) = ledger
            .apply_boundary(
                context,
                thread_id,
                run_id,
                awaken_runtime_contract::boundary::BoundaryObservationScope::DurableStepBoundary,
            )
            .await?
        {
            disposition = Some(RunDisposition::awaiting(pause_ticket(
                context,
                resolved,
                run_id,
                delegation_origin,
                reason,
            )));
            emit(
                context,
                run_id,
                AgentEvent::Fact(Fact::Awaiting {
                    pending_tool_use_id: None,
                }),
            )
            .await;
            break;
        }

        // The environment to drive this step: the live-refreshed one when a
        // dynamic plugin's tool face changed, else the resolved base.
        let env = live_env.current(runtime, resolved, &context.session_plugins, env);

        // RunState hooks stage state (G9/G30). A BeforeInference hook may also inject
        // request-only context (e.g. recalled memories), prepended to this
        // inference and never committed.
        prepare_step_hooks(
            env,
            context,
            run_id,
            source_step,
            &run_input,
            &mut store,
            &mut ledger,
        )
        .await?;
        // Request-only context the `BeforeInference` hooks wrote to state: the
        // kernel reads it here (single chokepoint) and prepends the flattened
        // per-producer blocks to this inference, never committing them (ADR-0055).
        let mut prelude = context.request_context.clone();
        prelude.extend(
            ContextMessages::load(&store)
                .map_err(|error| Error::Execution(error.to_string()))?
                .into_values()
                .flatten(),
        );
        let context_window = ContextWindow::load(&store)
            .map_err(|error| Error::Execution(error.to_string()))?
            .keep_last_at(ledger.transcript.len());

        // A persisted partial resumes only this drive's first step (see above);
        // it is consumed on the first inference call of that step.
        let step_resume = if step == 0 {
            resume_checkpoint.take()
        } else {
            None
        };
        let checkpoint_ref = checkpoint_ctx.as_ref();
        let final_step = resolved
            .spec
            .max_steps
            .is_some_and(|limit| limit > 1 && source_step + 1 == limit);
        let inference = infer_step(
            &llm,
            runtime,
            resolved,
            env,
            run_id,
            thread_id,
            source_step,
            &mut ledger,
            &mut store,
            &prelude,
            &discovery,
            checkpoint_ref,
            step_resume,
            context,
            context_window,
            final_step,
        );
        // Model/preparation reads observe cancellation at their own boundary.
        // Keep ownership of the enclosing future until a pending evidence
        // commit settles; otherwise its lost ACK could race terminal commit.
        let inference = inference.await;
        let inference = (!context.is_cancelled()).then_some(inference);
        let Some(inference) = inference else {
            disposition = Some(RunDisposition::ended(run_id.clone(), EndCause::Cancelled));
            break;
        };
        let (response, response_model_ref) = match inference {
            Ok(InferStepOutcome::PhaseFailed(error)) => return Err(error),
            Ok(InferStepOutcome::EvidenceUnavailable(error)) => {
                // Neither provider failover nor failure-streak tolerance may
                // turn an unknown durable write into another invocation.
                return Err(Error::Commit(error));
            }
            Ok(InferStepOutcome::Indeterminate) => {
                disposition = Some(RunDisposition::ended(
                    run_id.clone(),
                    EndCause::Indeterminate,
                ));
                break;
            }
            Ok(InferStepOutcome::Response {
                response,
                model_ref,
            }) => (response, model_ref),
            Ok(InferStepOutcome::Await(reason)) => {
                disposition = Some(RunDisposition::awaiting(pause_ticket(
                    context,
                    resolved,
                    run_id,
                    delegation_origin,
                    reason,
                )));
                emit(
                    context,
                    run_id,
                    AgentEvent::Fact(Fact::Awaiting {
                        pending_tool_use_id: None,
                    }),
                )
                .await;
                break;
            }
            Err(err) => {
                disposition = Some(RunDisposition::ended(
                    run_id.clone(),
                    EndCause::Error(Failure::Inference {
                        code: err.code().to_string(),
                        message: err.to_string(),
                        retry_after_secs: err
                            .retry_after()
                            .or_else(|| err.reset_hint())
                            .map(|duration| duration.as_secs()),
                    }),
                ));
                break;
            }
        };

        // Record this step's token usage as committed thread truth, attributed to the
        // bound model and accumulated across steps and runs, so an adapter can surface
        // a session's usage (total or per-model) by reading thread state — the runtime
        // records the fact without naming any wire, and it survives a restart. A step
        // whose provider reported no usage records nothing.
        if let Some(step_usage) = response.usage {
            fold_thread_usage(
                &mut store,
                &mut ledger.staged_state,
                "thread usage state drifted; skipping record",
                |usage| usage.record(&response_model_ref, step_usage),
            );
            if context_window.is_none() && step_usage.prompt_tokens > 0 {
                let pruned_tool_results =
                    awaken_runtime_contract::plugin::ToolResultPruneMap::load_or_default(&store)
                        .len();
                let snap_cmd = awaken_runtime_contract::plugin::LastPromptUsage::write(
                    &awaken_runtime_contract::plugin::LastPromptUsageSnapshot {
                        prompt_tokens: step_usage.prompt_tokens,
                        transcript_len: ledger.transcript.len(),
                        pruned_tool_results,
                    },
                );
                store.apply(&snap_cmd);
                ledger.staged_state.push(snap_cmd);
            }
        }

        run_phase_hooks(
            env,
            context,
            run_id,
            source_step,
            PhaseKind::AfterInference,
            &mut store,
            &mut ledger,
            None,
        )
        .await?;

        // A cancel may have landed while inference was in flight; observe it at
        // this step boundary and discard the model output.
        if context.is_cancelled() {
            disposition = Some(RunDisposition::ended(run_id.clone(), EndCause::Cancelled));
            break;
        }

        // Commit the assistant step verbatim — text and tool-use blocks may
        // interleave. The text already streamed to the live sink; the committed
        // message is the assembled whole.
        // Reverse the model-facing tool id back to its canonical id (ADR-0053) at the
        // single ingress, BEFORE any gate / delegation / dispatch / audit — so an alias
        // (or an MCP-tool alias) never leaks past this boundary; every internal consumer
        // sees the canonical id. Identity when the agent has no tool presentation.
        let calls: Vec<ToolCall> = response
            .output
            .tool_calls()
            .into_iter()
            .map(|mut call| {
                call.tool_id = resolved
                    .spec
                    .tool_presentation
                    .resolve(&call.tool_id)
                    .to_string();
                call
            })
            .collect();
        let assistant = assistant_message(run_id, source_step, response.output.blocks);
        ledger.push_message(assistant);

        // A non-tool MaxTokens response reaches this boundary when its in-place
        // continuation budget is exhausted (including a configured zero budget)
        // or when it contains no continuable text. Preserve any last partial in
        // the ordinary terminal ThreadCommit, but never misreport incomplete
        // output as NaturalEnd.
        if response.stop_reason == Some(StopReason::MaxTokens) && calls.is_empty() {
            disposition = Some(RunDisposition::ended(
                run_id.clone(),
                EndCause::Error(Failure::Inference {
                    code: "max_tokens_exhausted".to_string(),
                    message: "model output remained truncated after the continuation budget was exhausted"
                        .to_string(),
                    retry_after_secs: None,
                }),
            ));
            break;
        }

        // A non-compliant model can still emit a typed tool call despite the
        // reserved-final instruction. Never execute that call: the hard ceiling
        // remains authoritative and the run ends MaxSteps.
        if final_step && !calls.is_empty() {
            disposition = Some(RunDisposition::ended(run_id.clone(), EndCause::MaxSteps));
            break;
        }

        // A text-only step (no tool requests) is a natural end — unless queued
        // live input or a run-end guard keeps the loop going. Queued input is
        // drained first: a message the caller already addressed to this run
        // preempts any guard's end-of-run verdict, exactly as if it had arrived
        // one step earlier.
        if calls.is_empty() {
            // The safe loop boundary (ADR-0054): drain queued live input, honour an
            // operator pause, else fall through to the run-end guard. Shared with
            // every executor via the kernel `evaluate_boundary`.
            match ledger
                .apply_boundary(
                    context,
                    thread_id,
                    run_id,
                    awaken_runtime_contract::boundary::BoundaryObservationScope::ModelCompletion,
                )
                .await?
            {
                StepBoundary::Continue => continue,
                StepBoundary::Await(reason) => {
                    disposition = Some(RunDisposition::awaiting(pause_ticket(
                        context,
                        resolved,
                        run_id,
                        delegation_origin,
                        reason,
                    )));
                    emit(
                        context,
                        run_id,
                        AgentEvent::Fact(Fact::Awaiting {
                            pending_tool_use_id: None,
                        }),
                    )
                    .await;
                    break;
                }
                StepBoundary::Idle => {}
            }
            // The runtime owns *when* the loop stops; a guard supplies the
            // predicate and any feedback. Its `detail` is opaque
            // (anti-corruption): the kernel forwards it, never interprets it.
            match consult_run_end(
                env,
                run_id,
                &ledger.transcript,
                forced_continuations,
                context,
                &store,
            )
            .await
            {
                RunEndOutcome::Steer { feedback, detail } => {
                    // Live progress (best-effort) and durable truth (committed with
                    // the run): the round is both streamed and recorded, so the
                    // round history survives a crash/resume (G1/G13).
                    ledger.audit.push(continuation_event(&detail));
                    emit(
                        context,
                        run_id,
                        AgentEvent::Fact(Fact::Continuation {
                            steered: true,
                            detail,
                        }),
                    )
                    .await;
                    let message = feedback_message(run_id, forced_continuations, feedback);
                    ledger.push_message(message);
                    forced_continuations += 1;
                    continue;
                }
                RunEndOutcome::Complete { detail } => {
                    ledger.audit.push(continuation_event(&detail));
                    emit(
                        context,
                        run_id,
                        AgentEvent::Fact(Fact::Continuation {
                            steered: false,
                            detail,
                        }),
                    )
                    .await;
                    disposition = Some(RunDisposition::ended(run_id.clone(), EndCause::NaturalEnd));
                    break;
                }
                RunEndOutcome::End => {
                    disposition = Some(RunDisposition::ended(run_id.clone(), EndCause::NaturalEnd));
                    break;
                }
            }
        }

        if !run_budget.is_unlimited()
            && let Some(reason) = run_budget
                .check_wall_time(run_started.elapsed())
                .or_else(|| run_budget.check_tokens(run_tokens_used(&store)))
                .or_else(|| {
                    run_budget.check_tool_calls(run_tool_calls_used.saturating_add(calls.len()))
                })
        {
            disposition = Some(RunDisposition::ended(
                run_id.clone(),
                EndCause::Stopped(reason),
            ));
            break;
        }
        run_tool_calls_used = run_tool_calls_used.saturating_add(calls.len());

        // Otherwise run each requested tool and feed the results back. A call that
        // awaits or fails the run returns its disposition here, ending the step
        // loop; every call answered with a result returns `None` and the loop goes on.
        let tool_execution = run_tool_phase(
            runtime,
            context,
            delegation_origin,
            resolved,
            env,
            run_id,
            thread_id,
            source_step,
            calls,
            &mut ledger,
            &mut store,
            &mut discovery,
        );
        // Physical/hook waits observe cancellation inside dispatch. Keep this
        // owner alive until any started raw-result checkpoint ACK/error settles.
        let tool_execution = tool_execution.await;
        match dispatch::tool_execution_disposition(run_id, tool_execution) {
            Ok(Some(reached)) => {
                disposition = Some(reached);
                break;
            }
            Ok(None) => {}
            Err(error) => return Err(error),
        }

        // StepEnd fires at the boundary between steps that continue the loop.
        run_phase_hooks(
            env,
            context,
            run_id,
            source_step,
            PhaseKind::StepEnd,
            &mut store,
            &mut ledger,
            None,
        )
        .await?;
    }

    // A completed tool at the step ceiling is also a genuine durable boundary,
    // even though no next inference is permitted. Preserve the completed work
    // before reading the input source; a gap cannot manufacture MaxSteps truth.
    // Legacy runs keep their original terminal/commit timing.
    if disposition.is_none() && context.operator_input.is_some() {
        if !ledger.commit_if_dirty(context, thread_id, run_id).await? {
            disposition = Some(RunDisposition::ended(
                run_id.clone(),
                EndCause::Error(Failure::StateConflict),
            ));
        } else if let StepBoundary::Await(reason) = ledger
            .apply_boundary(
                context,
                thread_id,
                run_id,
                awaken_runtime_contract::boundary::BoundaryObservationScope::DurableStepBoundary,
            )
            .await?
        {
            disposition = Some(RunDisposition::awaiting(pause_ticket(
                context,
                resolved,
                run_id,
                delegation_origin,
                reason,
            )));
            emit(
                context,
                run_id,
                AgentEvent::Fact(Fact::Awaiting {
                    pending_tool_use_id: None,
                }),
            )
            .await;
        }
    }

    // No early end means the loop exhausted its step ceiling.
    let disposition =
        disposition.unwrap_or_else(|| RunDisposition::ended(run_id.clone(), EndCause::MaxSteps));
    if matches!(disposition.state(), RunState::Ended(_))
        && let Some(batch) = ActiveToolBatch::load(&store)
            .map_err(|error| Error::Execution(error.to_string()))?
            .filter(|batch| {
                batch.run_id() == run_id
                    && batch
                        .calls()
                        .iter()
                        .any(|call| matches!(&call.phase, ToolCallPhase::Returned(_)))
            })
    {
        // Direct SDK callers may have a commit port without a reader. Carry
        // the known batch into the existing terminal sealing frame too.
        ledger
            .staged_state
            .push(ActiveToolBatch::write(&Some(batch)));
    }
    Ok(ledger.into_step_result(disposition))
}

/// The loop's batch-recovery phase, heap-owned (see `PhaseFuture`).
#[allow(clippy::too_many_arguments)]
pub(super) fn recover_tool_phase<'a>(
    runtime: &'a Runtime,
    context: &'a RuntimeRunContext,
    delegation_origin: Option<&'a DelegationOrigin>,
    resolved: &'a ResolvedRun,
    env: &'a ResolvedExecutionEnv,
    run_id: &'a RunId,
    thread_id: &'a ThreadId,
    ledger: &'a mut StepLedger,
    store: &'a mut Store,
    discovery: &'a mut ToolDiscoveryState,
) -> PhaseFuture<'a, Result<Option<RunDisposition>>> {
    Box::pin(dispatch::recover_pending_tool_batch(
        runtime,
        context,
        delegation_origin,
        resolved,
        env,
        run_id,
        thread_id,
        ledger,
        store,
        discovery,
    ))
}

/// The loop's tool-execution phase, heap-owned (see `PhaseFuture`).
#[allow(clippy::too_many_arguments)]
fn run_tool_phase<'a>(
    runtime: &'a Runtime,
    context: &'a RuntimeRunContext,
    delegation_origin: Option<&'a DelegationOrigin>,
    resolved: &'a ResolvedRun,
    env: &'a ResolvedExecutionEnv,
    run_id: &'a RunId,
    thread_id: &'a ThreadId,
    step: usize,
    calls: Vec<ToolCall>,
    ledger: &'a mut StepLedger,
    store: &'a mut Store,
    discovery: &'a mut ToolDiscoveryState,
) -> PhaseFuture<'a, Result<Option<RunDisposition>>> {
    Box::pin(dispatch::run_tool_calls(
        runtime,
        context,
        delegation_origin,
        resolved,
        env,
        run_id,
        thread_id,
        step,
        calls,
        ledger,
        store,
        discovery,
    ))
}

/// Stage step state before the request-only inference context is assembled.
#[allow(clippy::too_many_arguments)]
async fn prepare_step_hooks(
    env: &ResolvedExecutionEnv,
    context: &RuntimeRunContext,
    run_id: &RunId,
    step: usize,
    run_input: &std::sync::Arc<[Message]>,
    store: &mut Store,
    ledger: &mut StepLedger,
) -> Result<()> {
    for kind in [
        PhaseKind::StepStart,
        PhaseKind::BeforeInference {
            run_input: run_input.clone(),
        },
    ] {
        run_phase_hooks(env, context, run_id, step, kind, store, ledger, None).await?;
    }
    Ok(())
}

/// Apply each phase reaction to the one Step ledger. Both state and durable
/// messages reach subsequent hooks and the next inference, then commit together.
/// Request-only context still uses ContextMessages and is never a ledger message.
#[allow(clippy::too_many_arguments)]
async fn run_phase_hooks(
    env: &ResolvedExecutionEnv,
    context: &RuntimeRunContext,
    run_id: &RunId,
    step: usize,
    kind: PhaseKind,
    store: &mut Store,
    ledger: &mut StepLedger,
    observed_input: Option<&[awaken_runtime_contract::llm::ChatMessage]>,
) -> Result<()> {
    let ctx = PhaseContext {
        run_id: run_id.clone(),
        step,
        kind,
    };
    let reaction = collect_phase_reactions(
        env,
        context,
        &ctx,
        &ledger.transcript,
        store,
        observed_input,
    )
    .await?;
    for command in &reaction.state {
        store.apply(command);
    }
    ledger.staged_state.extend(reaction.state);
    for message in reaction.messages {
        ledger.push_message(message);
    }
    Ok(())
}

/// One transactional fold for ordinary, observed-input and AfterTool hooks.
/// Err abandons the entire local tail, including FSM instances/metrics/reminders;
/// it is an attempt error, never a synthetic provider or Run failure category.
pub(super) async fn collect_phase_reactions(
    env: &ResolvedExecutionEnv,
    context: &RuntimeRunContext,
    ctx: &PhaseContext,
    conversation: &[Message],
    state: &Store,
    observed_input: Option<&[awaken_runtime_contract::llm::ChatMessage]>,
) -> Result<awaken_runtime_contract::plugin::HookReaction> {
    let mut work = state.clone();
    let mut transcript = conversation.to_vec();
    let mut combined = awaken_runtime_contract::plugin::HookReaction::default();
    for hook in env.hooks_for(ctx.kind.point()) {
        let visible = if matches!(&ctx.kind, PhaseKind::AfterTool(_)) {
            conversation
        } else {
            &transcript
        };
        let reaction = if let Some(input) = observed_input {
            context
                .physical_quiescence
                .observe_return(hook.on_model_input(ctx, input, visible, &work))
                .await
        } else {
            context
                .physical_quiescence
                .observe_return(hook.on_phase(ctx, visible, &work))
                .await
        };
        let reaction = match reaction {
            Err(Error::Indeterminate) => {
                context.physical_quiescence.mark_uncertain();
                return Err(Error::Indeterminate);
            }
            outcome => outcome?,
        };
        for command in &reaction.state {
            work.apply(command);
        }
        transcript.extend(reaction.messages.iter().cloned());
        combined.state.extend(reaction.state);
        combined.messages.extend(reaction.messages);
    }
    Ok(combined)
}

/// The runtime's view of a run-end consultation, folding the registered guards'
/// decisions: the first guard that steers wins; otherwise the run ends carrying
/// the last guard's completion detail; with no guards at all it just ends.
enum RunEndOutcome {
    End,
    Complete {
        detail: serde_json::Value,
    },
    Steer {
        feedback: String,
        detail: serde_json::Value,
    },
}

/// Consult the run-end continuation guards at a natural-end boundary. Guards are
/// consulted in dependency order; a `Steer` short-circuits (a guard wants another
/// step). Their `detail` is opaque to the runtime (G2 neutrality) — forwarded,
/// never interpreted.
async fn consult_run_end(
    env: &ResolvedExecutionEnv,
    run_id: &RunId,
    conversation: &[Message],
    forced_continuations: usize,
    context: &RuntimeRunContext,
    state: &Store,
) -> RunEndOutcome {
    let guards = env.run_end_guards();
    if guards.is_empty() {
        return RunEndOutcome::End;
    }
    let mut completion = None;
    for guard in guards {
        let ctx = RunEndContext {
            run_id: run_id.clone(),
            conversation,
            forced_continuations,
            cancellation: context.cancellation.as_ref(),
            state,
        };
        match context
            .physical_quiescence
            .observe_return(guard.evaluate(&ctx))
            .await
        {
            RunEndDecision::Steer { feedback, detail } => {
                return RunEndOutcome::Steer { feedback, detail };
            }
            RunEndDecision::Complete { detail } => completion = Some(detail),
        }
    }
    completion
        .map(|detail| RunEndOutcome::Complete { detail })
        .unwrap_or(RunEndOutcome::End)
}

/// A committed event for one run-end continuation round. The opaque `detail` is
/// forwarded verbatim (the kernel never interprets it, G2); committing it makes
/// the round history durable truth the host projects, not a best-effort stream.
fn continuation_event(detail: &serde_json::Value) -> EventDraft {
    RunEvent::Continuation {
        detail: detail.clone(),
    }
    .into()
}

/// The user message a steered continuation injects before looping. Its id is
/// run-scoped and distinct from the step-based assistant/tool message ids.
fn feedback_message(run_id: &RunId, nth: usize, feedback: String) -> Message {
    Message {
        id: MessageId::steer(run_id, nth),
        role: Role::User,
        content: vec![ContentBlock::text(feedback)],
    }
}

/// A no-tool awaiting ticket for any safe-boundary pause: the Run awaits with no
/// pending tool and no call id, correlated by Run id. The owning authority may
/// resume it explicitly or automatically without fabricating a tool result.
fn pause_ticket(
    context: &RuntimeRunContext,
    resolved: &ResolvedRun,
    run_id: &RunId,
    delegation_origin: Option<&DelegationOrigin>,
    reason: PauseReason,
) -> ResumeTicket {
    ResumeTicket::new(
        &run_id.0,
        run_id.clone(),
        ThreadId(String::new()), // filled in finish via the commit thread id
        &resolved.snapshot_id.0,
        &resolved.spec.catalog_fingerprint.0,
        AwaitTarget::Pause(reason),
    )
    .with_delegation_origin(delegation_origin.cloned())
    .with_inherited_toolsets(context.inherited_toolsets.clone())
    .with_data_subject(
        context
            .capture
            .subject
            .as_ref()
            .map(|subject| subject.0.clone()),
    )
}
