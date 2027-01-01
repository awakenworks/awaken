use super::*;
use awaken_session_types::SessionId;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct ContinuationRuntime {
    require_restore_projection: AtomicBool,
    fail_quiesce_once: AtomicBool,
    fail_checkpoint_once: AtomicBool,
    fail_prepare_once: AtomicBool,
    fail_dispose_once: AtomicBool,
    fail_restore_once: AtomicBool,
    fail_adopt_once: AtomicBool,
    fail_delete_once: AtomicBool,
    quiesces: AtomicUsize,
    checkpoints: AtomicUsize,
    preparations: AtomicUsize,
    disposals: AtomicUsize,
    restores: AtomicUsize,
    projection_attempts: AtomicUsize,
    adoption_attempts: AtomicUsize,
    deletes: AtomicUsize,
    terminal_cleanups: AtomicUsize,
    terminal_checkpoint_projections: AtomicUsize,
    checkpoint_scopes: Mutex<Vec<(String, u64)>>,
    expected_mcp_generations: Mutex<Vec<Vec<crate::session_mcp::McpGenerationRef>>>,
    quiescence_mcp_override: Mutex<Option<Vec<crate::session_mcp::McpGenerationRef>>>,
    source_tuples: Mutex<Vec<(&'static str, String, String, String)>>,
    preparation_effects: Mutex<Vec<awaken_session_contract::SourceReleasePreparationEffect>>,
    disposal_authorizations: Mutex<Vec<awaken_provisioning_contract::SandboxDisposalAuthorization>>,
    projection_installs: Mutex<
        Vec<(
            String,
            awaken_session_execution_contract::FrozenSessionProjection,
            awaken_session_execution_contract::SessionProjectionInstallMode,
        )>,
    >,
    adoptions: Mutex<Vec<(String, String, String)>>,
    /// Hold the next checkpoint effect after it starts until released.
    checkpoint_gate: Mutex<Option<CheckpointGate>>,
}

/// One held checkpoint effect: `entered` fires when the effect starts and the
/// effect returns only after `release`. `digest`, when set, is the held
/// upload's own content digest, so its observation differs from a concurrent
/// owner's upload of the same effect.
#[derive(Clone, Default)]
struct CheckpointGate {
    entered: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    digest: Option<String>,
}

#[async_trait::async_trait]
impl SessionRuns for ContinuationRuntime {
    async fn run(
        &self,
        _agent: &str,
        _thread: &str,
        _content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
        unreachable!("continuation tests do not execute a model")
    }

    async fn resume(
        &self,
        _thread: &str,
        _tool_use_id: &str,
        _decision: awaken_agent_contract::agent::awaiting::PermissionDecision,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
        unreachable!("continuation tests do not resume")
    }

    async fn resume_custom(
        &self,
        _thread: &str,
        _tool_use_id: &str,
        _content: Vec<awaken_agent_contract::agent::content::ContentBlock>,
        _is_error: bool,
    ) -> Result<awaken_runtime_contract::runs::StepOutcome, RunError> {
        unreachable!("continuation tests do not resume")
    }

    fn model(&self) -> String {
        "continuation-test".into()
    }
}

awaken_session_execution_contract::neutral_role!(ChildRunCoordination for ContinuationRuntime);

awaken_session_execution_contract::neutral_role!(SessionCoordinationReads for ContinuationRuntime);

awaken_session_execution_contract::neutral_role!(BudgetAccounting for ContinuationRuntime);

awaken_session_execution_contract::neutral_role!(StreamingRuns for ContinuationRuntime);

awaken_session_execution_contract::neutral_role!(LiveInboxAccess for ContinuationRuntime);

awaken_session_execution_contract::neutral_role!(CapabilityRuntime for ContinuationRuntime);

#[async_trait::async_trait]
impl awaken_session_execution_contract::RealizationRuntime for ContinuationRuntime {
    async fn bind_run_free_realization_driver(
        &self,
        permit: awaken_session_execution_contract::SessionRealizationPermit,
    ) -> Result<
        awaken_session_execution_contract::SessionRealizationPermit,
        awaken_runtime_contract::runs::RunError,
    > {
        Ok(permit)
    }

    fn observe_realization_request(
        &self,
    ) -> Result<awaken_lease_contract::authority::AuthorityProofStarted, RunError> {
        crate::tests::test_realization_request_started()
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Reconcile the existing Runtime projections through the given Control
    /// owner. Local and Worker deployment use one slot-based selection and
    /// physical-cutoff refresh algorithm; no durable Session rescan is implied.
    async fn renew_session_realization_projections(
        &self,
        control: &dyn awaken_session_execution_contract::SessionRealizationControl,
        owner: &str,
        runtime_incarnation: &str,
        timing: awaken_lease_contract::authority::AuthorityLeaseTiming,
    ) -> Result<usize, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .renew_session_realization_projections(control, owner, runtime_incarnation, timing)
            .await
    }

    async fn install_session_projection(
        &self,
        thread: &str,
        projection: awaken_session_execution_contract::FrozenSessionProjection,
        mode: awaken_session_execution_contract::SessionProjectionInstallMode,
    ) -> Result<(), awaken_session_execution_contract::SessionRealizationEffectFailure> {
        self.projection_attempts.fetch_add(1, Ordering::SeqCst);
        let successful_install = (thread.to_string(), projection.clone(), mode.clone());
        install_complete_test_projection(self, thread, projection, mode).await?;
        self.projection_installs
            .lock()
            .unwrap()
            .push(successful_install);
        Ok(())
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Install a monotonic same-owner/same-incarnation/same-epoch successor of
    /// an already-installed realization fence. This is the only lease-only
    /// Runtime mutation; it deliberately carries no projection or phase action.
    async fn renew_session_realization_lease(
        &self,
        thread: &str,
        lease: awaken_session_execution_contract::ObservedSessionRealizationLease,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .renew_session_realization_lease(thread, lease)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Forget one failed realization fence from disposable Runtime state. The
    /// aggregate remains the sole lease authority: this hook only prevents a
    /// later retry from authorizing effects with a lease that Control has
    /// already failed or may have failed before losing its response.
    async fn invalidate_session_realization_lease(
        &self,
        thread: &str,
        lease: &crate::session_resource::SessionRealizationLease,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .invalidate_session_realization_lease(thread, lease)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::EnvironmentRuntime for ContinuationRuntime {
    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Replace the complete Session-local tool configuration after an
    /// idle-session update.
    /// Implementations rebuild the disposable runtime context; durable desired
    /// state has already committed before this projection call.
    async fn replace_session_tools(
        &self,
        thread: &str,
        tools: awaken_session_configuration_contract::SessionToolConfiguration,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .replace_session_tools(thread, tools)
            .await
    }

    async fn adopt_session_environment(
        &self,
        agent: &str,
        thread: &str,
        binding: &str,
    ) -> Result<(), RunError> {
        self.adoption_attempts.fetch_add(1, Ordering::SeqCst);
        if self.fail_adopt_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected adoption failure"));
        }
        self.adoptions.lock().unwrap().push((
            agent.to_string(),
            thread.to_string(),
            binding.to_string(),
        ));
        Ok(())
    }

    async fn quiesce_session_environment(
        &self,
        _thread: &str,
        operation: &awaken_session_contract::SessionEnvironmentOperation,
        source_effect_id: &str,
        source_binding: &str,
        generation: &awaken_session_contract::SandboxGeneration,
        expected_mcp_generations: &[crate::session_mcp::McpGenerationRef],
    ) -> Result<awaken_session_contract::QuiescenceReceipt, RunError> {
        self.quiesces.fetch_add(1, Ordering::SeqCst);
        self.source_tuples.lock().unwrap().push((
            "quiesce",
            source_effect_id.into(),
            source_binding.into(),
            generation.id().to_owned(),
        ));
        self.expected_mcp_generations
            .lock()
            .unwrap()
            .push(expected_mcp_generations.to_vec());
        if self.fail_quiesce_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected quiescence crash"));
        }
        let mcp_generations = self
            .quiescence_mcp_override
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| expected_mcp_generations.to_vec());
        Ok(awaken_session_contract::QuiescenceReceipt {
            effect_id: operation.effect_id().to_owned(),
            generation_id: generation.id().to_owned(),
            activity_epoch: operation.activity_epoch(),
            live_environment_effects: 0,
            mcp_generations,
        })
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Resolve the current versions of already-authorized Skill resource ids once
    /// at Session creation. The implementation receives only a trusted Workspace
    /// and resource ids; it performs no principal/role/policy decision.
    async fn resolve_session_skills(
        &self,
        workspace_id: &str,
        skills: &[awaken_agent_contract::AgentSkillBinding],
    ) -> Result<
        Vec<crate::session_resource::ResolvedSkillBinding>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .resolve_session_skills(workspace_id, skills)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::RealizationEffects for ContinuationRuntime {
    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Validate the exact provider-effective Sandbox layout without publishing
    /// process-local state or performing provider, cache, Skill, File, Vault,
    /// Repository, or Git I/O. Session creation and Resource mutation call this
    /// before their durable/effect boundaries; Runtime repeats it at the final
    /// realization edge as defense in depth.
    fn validate_session_sandbox_layout(
        &self,
        thread: &str,
        layout: &awaken_session_configuration_contract::SessionSandboxLayout,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .validate_session_sandbox_layout(thread, layout)
    }

    async fn checkpoint_session_environment(
        &self,
        _thread: &str,
        request: awaken_session_contract::SandboxCheckpointRequest,
    ) -> Result<awaken_session_contract::CheckpointReceipt, RunError> {
        self.checkpoints.fetch_add(1, Ordering::SeqCst);
        self.source_tuples.lock().unwrap().push((
            "checkpoint",
            request.source_effect_id.clone(),
            request.source_binding.clone(),
            request.generation.id().to_owned(),
        ));
        self.checkpoint_scopes
            .lock()
            .unwrap()
            .push((request.workspace_id.clone(), request.created_at_unix_ms));
        let gate = self.checkpoint_gate.lock().unwrap().take();
        let mut digest = "digest".to_owned();
        if let Some(gate) = gate {
            gate.entered.notify_one();
            tokio::time::timeout(std::time::Duration::from_secs(4), gate.release.notified())
                .await
                .expect("the held checkpoint is released within its frozen bound");
            if let Some(held) = gate.digest {
                digest = held;
            }
        }
        if self.fail_checkpoint_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected upload crash"));
        }
        Ok(awaken_session_contract::CheckpointReceipt {
            effect_id: request.operation.effect_id().to_owned(),
            generation_id: request.generation.id().to_owned(),
            checkpoint: awaken_provisioning_contract::SandboxCheckpointRef {
                id: "object".into(),
                format: request.format,
                digest,
                size_bytes: 10,
                created_at_unix_ms: request.created_at_unix_ms,
                expires_at_unix_ms: request.expires_at_unix_ms,
                environment_fingerprint: request.generation.environment_fingerprint().to_owned(),
                base_image_fingerprint: request.generation.base_image_fingerprint().to_owned(),
                excluded_mounts: Vec::new(),
                suspend_effect_id: request.operation.effect_id().to_owned(),
            },
        })
    }

    async fn prepare_checkpoint_source_disposal(
        &self,
        _thread: &str,
        preparation: &awaken_session_contract::SourceReleasePreparationEffect,
        generation: &awaken_session_contract::SandboxGeneration,
        source_binding: &str,
    ) -> Result<awaken_session_contract::SourceReleasePreparedReceipt, RunError> {
        self.preparations.fetch_add(1, Ordering::SeqCst);
        self.preparation_effects
            .lock()
            .unwrap()
            .push(preparation.clone());
        if self.fail_prepare_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected source preparation crash"));
        }
        let provider_prepared_effect_fence = preparation
            .sandbox_effect_fence()
            .map_err(|error| RunError::internal(error.to_string()))?;
        awaken_session_contract::SourceReleasePreparedReceipt::try_new(
            preparation.clone(),
            provider_prepared_effect_fence,
            generation,
            source_binding,
        )
        .map_err(|error| RunError::internal(error.to_string()))
    }

    async fn dispose_prepared_checkpoint_source(
        &self,
        _thread: &str,
        disposal: &awaken_session_contract::SourceReleaseDisposal,
    ) -> Result<awaken_session_contract::SourceDisposedReceipt, RunError> {
        self.disposals.fetch_add(1, Ordering::SeqCst);
        self.disposal_authorizations.lock().unwrap().push(
            disposal.sandbox_disposal_authorization().map_err(|error| {
                RunError::unavailable_classified("test_source_disposal_invalid", error.to_string())
            })?,
        );
        if self.fail_dispose_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected disposal crash"));
        }
        Ok(awaken_session_contract::SourceDisposedReceipt {
            effect_id: disposal.operation().effect_id().to_owned(),
            generation_id: disposal.generation().id().to_owned(),
            source_binding: disposal.source_binding().into(),
            terminated: true,
        })
    }

    async fn restore_checkpointed_session_environment(
        &self,
        request: awaken_provisioning_contract::SandboxRestoreRequest,
        realization: &awaken_session_configuration_contract::resource::SessionRealizationLease,
    ) -> Result<awaken_session_contract::RestoreReceipt, RunError> {
        self.restores.fetch_add(1, Ordering::SeqCst);
        if self.require_restore_projection.load(Ordering::SeqCst) {
            let installs = self.projection_installs.lock().unwrap();
            let installed = installs.iter().any(|(_, projection, mode)| {
                matches!(&projection.environment, awaken_session_contract::SessionEnvironmentState::Restoring { operation, .. } if operation.effect_id() == request.effect_id)
                    && matches!(mode, awaken_session_execution_contract::SessionProjectionInstallMode::Realization { lease, prepare_session: false } if &lease.lease == realization)
            });
            if !installed {
                return Err(RunError::unavailable(
                    "restore target grant was not installed before provider I/O",
                ));
            }
        }
        if self.fail_restore_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected restore crash"));
        }
        Ok(awaken_session_contract::RestoreReceipt {
            effect_id: request.effect_id,
            generation_id: request.generation_id,
            checkpoint_id: request.checkpoint.id,
            binding: "restored-binding".into(),
        })
    }

    async fn delete_session_checkpoint(
        &self,
        _thread: &str,
        _checkpoint: &awaken_provisioning_contract::SandboxCheckpointRef,
    ) -> Result<(), RunError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        if self.fail_delete_once.swap(false, Ordering::SeqCst) {
            return Err(RunError::unavailable("injected delete crash"));
        }
        Ok(())
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Apply one complete, aggregate-authored Resource transition. Live
    /// add/update/delete, rollback, and restart restoration converge here;
    /// Runtime never guesses the prior generation from a process-local cache or
    /// re-resolves Agent defaults/current Resource configuration.
    async fn apply_session_inputs(
        &self,
        thread: &str,
        transition: &crate::session_resource::SessionResourceTransition,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .apply_session_inputs(thread, transition)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Execute terminal Repository publication under the same realization
    /// generation that owns the cleanup command set and return either its
    /// secret-free receipt or one permanent compare-and-swap rejection. The
    /// caller verifies and durably records that outcome before ordinary root
    /// cleanup may dispose the shared environment. Runtimes must override this
    /// edge and carry the lease to the Repository transport boundary; falling
    /// back would erase the terminal ownership proof.
    async fn execute_terminal_repository_publication_for_lease(
        &self,
        command: awaken_session_contract::SessionRepositoryPublicationCommand,
        lease: &crate::session_resource::SessionRealizationLease,
    ) -> Result<
        awaken_session_contract::SessionRepositoryPublicationEffect,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .execute_terminal_repository_publication_for_lease(command, lease)
            .await
    }

    async fn dispose_terminal_cleanup_for_effect(
        &self,
        effect: awaken_session_contract::SessionTerminalCleanupDisposalEffect,
    ) -> Result<awaken_session_contract::SessionCleanupDisposalReceipt, RunError> {
        self.terminal_cleanups.fetch_add(1, Ordering::SeqCst);
        Ok(awaken_session_contract::SessionCleanupDisposalReceipt::new(
            &effect.command,
        ))
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::ThreadReads for ContinuationRuntime {
    async fn transcript_page(
        &self,
        _session: &::awaken_session_types::SessionId,
        _request: &::awaken_agent_contract::thread::read::transcript::TranscriptPageRequest,
    ) -> Result<
        ::awaken_agent_contract::thread::read::transcript::TranscriptPage,
        ::awaken_runtime_contract::runs::RunError,
    > {
        Err(::awaken_runtime_contract::runs::RunError::unavailable(
            "transcript pagination is unsupported",
        ))
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// True when durable truth already exists for `thread`. Session-id minting
    /// consults this to skip ids a previous process persisted; implementations
    /// MUST answer without materializing any per-thread state (no context
    /// build, no cache entry) — probing must be free of side effects. The
    /// default reports nothing, so an ephemeral host mints densely from 0.
    async fn owns_thread(
        &self,
        thread: &str,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .owns_thread(thread)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// The committed transcript for `thread`, in commit order. Used to rehydrate a
    /// session whose in-memory record was lost (e.g. after a process restart) from
    /// durable truth: a non-empty result means the thread exists in the store. The
    /// default reports nothing, so an ephemeral host never rehydrates.
    async fn committed_messages(
        &self,
        thread: &str,
    ) -> Result<
        Vec<awaken_agent_contract::agent::message::Message>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .committed_messages(thread)
            .await
    }

    async fn session_thread_recovery_snapshot(
        &self,
        _session_id: &SessionId,
        _thread_id: &str,
    ) -> Result<Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>, RunError>
    {
        Ok(None)
    }

    // R0 None preserves the original fixture behavior. R1 Some refuses
    // before any recorded-prefix read; this fake owns no transaction resource.
    async fn session_thread_run_recovery_snapshot(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
        run_id: &awaken_agent_contract::agent::run::Id,
        resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
    ) -> Result<
        Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
        awaken_runtime_contract::runs::RunError,
    > {
        if resource.is_some() {
            return Err(::awaken_runtime_contract::runs::RunError::unavailable(
                "this fixture does not support retained recovery resources",
            ));
        }
        awaken_session_execution_contract::select_recovery_snapshot_run(
            self.session_thread_recovery_snapshot(session_id, thread_id)
                .await?,
            run_id,
        )
    }

    async fn session_model_request_usage(
        &self,
        session_id: &::awaken_session_types::SessionId,
        current: &::awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
        resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
    ) -> Result<
        Vec<::awaken_session_contract::SessionUsage>,
        ::awaken_runtime_contract::runs::RunError,
    > {
        ::awaken_session_execution_contract::ThreadReads::session_model_request_usage(
            &::awaken_session_execution_contract::NeutralRuntime,
            session_id,
            current,
            resource,
        )
        .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Read the durable disposition of one logical child Thread through its
    /// parent Session's physical commit partition. Legacy Threads without the
    /// state cell remain Active.
    async fn session_thread_disposition(
        &self,
        session_id: &awaken_session_types::SessionId,
        thread_id: &str,
    ) -> Result<awaken_agent_contract::ThreadDisposition, awaken_runtime_contract::runs::RunError>
    {
        awaken_session_execution_contract::NeutralRuntime
            .session_thread_disposition(session_id, thread_id)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Read one exact terminal Outcome projection from committed Thread truth.
    /// `None` means the id is absent or still active. Implementations must not
    /// resume the Outcome or reconstruct a terminal from an in-process
    /// [`awaken_runtime_contract::runs::StepOutcome`].
    async fn committed_outcome_projection(
        &self,
        thread: &str,
        outcome_id: &str,
    ) -> Result<
        Option<awaken_session_execution_contract::CommittedOutcomeProjection>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .committed_outcome_projection(thread, outcome_id)
            .await
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::TerminalCleanup for ContinuationRuntime {
    async fn prepare_terminal_cleanup_for_effect(
        &self,
        effect: awaken_session_contract::SessionTerminalCleanupEffect,
        _authorization: awaken_session_execution_contract::SessionTerminalCleanupPreparationAuthorization,
    ) -> Result<awaken_session_contract::SessionCleanupPreparation, RunError> {
        let provider_prepared_effect_fence = effect
            .sandbox_effect_fence()
            .map_err(|error| RunError::internal(error.to_string()))?;
        awaken_session_contract::SessionCleanupPreparation::try_new(
            &effect,
            provider_prepared_effect_fence,
            Vec::new(),
        )
        .map_err(|error| RunError::internal(error.to_string()))
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Retire only a prepared child projection after Control durably accepts
    /// its exact preparation. The shared root Environment must remain until the
    /// aggregate-wide physical disposal is complete.
    async fn acknowledge_terminal_cleanup_preparation(
        &self,
        effect: &awaken_session_contract::SessionTerminalCleanupEffect,
    ) {
        awaken_session_execution_contract::NeutralRuntime
            .acknowledge_terminal_cleanup_preparation(effect)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Retire only the process-local teardown projection after Control has
    /// durably accepted the exact disposal receipt. No provider or Resource
    /// effect is permitted at this edge.
    async fn acknowledge_terminal_cleanup_disposal(
        &self,
        effect: &awaken_session_contract::SessionTerminalCleanupDisposalEffect,
    ) {
        awaken_session_execution_contract::NeutralRuntime
            .acknowledge_terminal_cleanup_disposal(effect)
            .await
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Retire a process-local terminal projection after Control reports that
    /// the aggregate has no remaining cleanup work. This closes final receipt
    /// response loss without replaying provider I/O or inventing another
    /// completion registry.
    async fn acknowledge_completed_terminal_cleanup(
        &self,
        session_id: &awaken_session_types::SessionId,
        lease: &crate::session_resource::SessionRealizationLease,
    ) {
        awaken_session_execution_contract::NeutralRuntime
            .acknowledge_completed_terminal_cleanup(session_id, lease)
            .await
    }

    async fn install_terminal_cleanup_assignment(
        &self,
        assignment: &awaken_session_execution_contract::SessionTerminalCleanupAssignment,
        _proof: awaken_session_execution_contract::ObservedSessionRealizationLease,
    ) -> Result<(), RunError> {
        if assignment.projection.environment.checkpoint().is_some() {
            self.terminal_checkpoint_projections
                .fetch_add(1, Ordering::SeqCst);
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::Outcomes for ContinuationRuntime {
    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Persist one Outcome aggregate without executing a Worker or Grader Run.
    /// The opaque id is supplied by the application command so crash replay and
    /// activity admission share one stable operation identity.
    async fn prepare_outcome(
        &self,
        thread: &str,
        outcome_id: &str,
        description: &str,
        rubric: &str,
        max_iterations: u32,
    ) -> Result<u64, awaken_runtime_contract::runs::RunError> {
        awaken_session_execution_contract::NeutralRuntime
            .prepare_outcome(thread, outcome_id, description, rubric, max_iterations)
            .await
    }

    async fn define_outcome(
        &self,
        _thread: &str,
        _description: &str,
        _rubric: &str,
        _max_iterations: u32,
        _executor: &dyn awaken_session_execution_contract::PreparedSessionRunAdmission,
    ) -> Result<awaken_session_execution_contract::OutcomeDrive, RunError> {
        unreachable!("continuation tests do not define outcomes")
    }

    // Former `awaken_session_execution_contract::SessionRuntime` default, kept verbatim: this implementation never
    // answered this role method with anything but the refusal below.
    /// Continue the active Outcome after the ordinary Run resume has committed.
    /// `None` proves there is no active aggregate; implementations must rebuild
    /// continuation exclusively from the Thread-owned Outcome state.
    async fn continue_outcome(
        &self,
        thread: &str,
        executor: &dyn awaken_session_execution_contract::PreparedSessionRunAdmission,
    ) -> Result<
        Option<awaken_session_execution_contract::OutcomeDrive>,
        awaken_runtime_contract::runs::RunError,
    > {
        awaken_session_execution_contract::NeutralRuntime
            .continue_outcome(thread, executor)
            .await
    }
}

pub(super) fn checkpoint_release_retention()
-> awaken_provisioning_contract::SandboxIdleRetentionPolicy {
    awaken_provisioning_contract::SandboxIdleRetentionPolicy {
        mode: awaken_provisioning_contract::SandboxIdleRetentionMode::CheckpointAndRelease,
        checkpoint_after_secs: 1,
        retention_secs: 100,
        expiry_behavior: Default::default(),
        max_checkpoint_bytes: 1024,
        max_checkpoint_duration_secs: 5,
        checkpoint_format: "awaken-fs-tar-v1".into(),
    }
}

pub(super) fn generated_session(id: &str) -> PersistedSession {
    let mut session = persisted(id, false, "idle");
    let baseline = match &mut session.baseline {
        awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) => baseline,
        _ => unreachable!(),
    };
    baseline.environment.idle_retention = checkpoint_release_retention();
    let generation = awaken_session_contract::SandboxGeneration::new(
        &awaken_session_types::SessionId::from(id),
        0,
        100_000,
        baseline.environment.config_fingerprint.0.clone(),
        "base",
    );
    session.environment = awaken_session_contract::SessionEnvironmentState::Resident {
        binding: "source-binding".into(),
        effect_id: Some("create".into()),
        generation: Some(generation),
        idle_since_unix_ms: Some(1),
    };
    session.realization = Some(crate::session_resource::SessionRealizationLease {
        owner: "continuation-worker-a".into(),
        runtime_incarnation: "continuation-runtime-a".into(),
        epoch: 4,
        // Generation/checkpoint retention uses the explicit continuation test
        // clock. The independent Session lease is read by the real Control
        // receipt publisher, so its live fixture uses that authority's clock.
        expires_at_unix_ms: awaken_time::system_clock().now().as_epoch_ms() + 300_000,
    });
    session
}

/// Add the one durable Active MCP generation used by continuation tests. This
/// fixture writes the same Session aggregate fields that the production MCP
/// admission owns; callers vary only the generation set and receipt returned by
/// the existing Runtime fake.
fn add_acknowledged_active_mcp(
    session: &mut PersistedSession,
    name: &str,
    generation: u64,
) -> crate::session_mcp::McpGenerationRef {
    let lease = crate::session_resource::SessionRealizationLease {
        owner: "worker-a".into(),
        // The source must be the same registered incarnation the real Control
        // verifies before Suspend intent; MCP and root retain this exact value.
        runtime_incarnation: awaken_worker_contract::WorkerIdentity::new("worker-a", "boot-1", 1)
            .lease_owner(),
        epoch: 7,
        expires_at_unix_ms: u64::MAX,
    };
    session.realization = Some(lease.clone());
    let attachment_id = crate::session_mcp::McpAttachmentId(name.into());
    let target =
        awaken_agent_contract::McpTarget::parse_http(format!("https://{name}.example.test/mcp"))
            .expect("continuation MCP fixture endpoint is valid");
    let witness = crate::session_mcp::McpGeneration::new(
        attachment_id.clone(),
        generation,
        crate::session_mcp::McpAttachmentContentDigest::of_content(
            &target,
            false,
            None,
            crate::session_mcp::McpAttachmentOrigin::Agent,
        ),
    );
    session
        .mcp
        .desired_names
        .get_or_insert_with(Default::default)
        .insert(name.into());
    session
        .mcp
        .attachments
        .push(crate::session_mcp::SessionMcpAttachment {
            attachment_id,
            name: name.into(),
            generation: witness.clone(),
            target,
            prompts_as_skills: false,
            origin: crate::session_mcp::McpAttachmentOrigin::Agent,
            credential: None,
            selected_plaintext_holder: None,
            state: crate::session_mcp::McpAttachmentState::Active,
            publication_acknowledged: true,
            realization: Some(crate::session_mcp::McpRealizationClaim {
                realization_id: format!("realize-{name}-{generation}"),
                runtime_incarnation: lease.runtime_incarnation.clone(),
                lease_epoch: lease.epoch,
                lease_expires_at_unix_ms: lease.expires_at_unix_ms,
                stage_idempotency_key: format!("stage-{name}-{generation}"),
            }),
            attempts: 1,
            last_error: None,
        });
    crate::session_mcp::McpGenerationRef::from_persisted(
        session.session_id.clone(),
        witness,
        lease.runtime_incarnation,
        lease.epoch,
        lease.expires_at_unix_ms,
    )
    .expect("MCP generation fence epoch is nonzero")
}

fn externally_placed(mut session: PersistedSession) -> PersistedSession {
    let awaken_session_configuration_contract::SessionBaselineState::Frozen(baseline) =
        &mut session.baseline
    else {
        unreachable!("continuation fixture baseline is frozen")
    };
    baseline.runtime_placement = awaken_session_types::SessionRuntimePlacement::Worker;
    session
}

fn memory_input(
    binding_id: &str,
    access: awaken_resource_contract::ResourceAccess,
) -> crate::session_resource::ResolvedInput {
    crate::session_resource::ResolvedInput {
        created_at_unix_ms: None,
        updated_at_unix_ms: None,
        binding_id: awaken_resource_contract::BindingId::from(binding_id),
        source: crate::session_resource::ResolvedInputSource::MemoryStore {
            memory_store_id: awaken_resource_contract::MemoryStoreId::from("continuation-memory"),
            config: awaken_resource_contract::MemoryStoreConfigVersion {
                memory_store_id: awaken_resource_contract::MemoryStoreId::from(
                    "continuation-memory",
                ),
                version: awaken_resource_contract::ConfigVersion(1),
                retention_policy: Default::default(),
            },
        },
        mount_path: format!("/memory/{binding_id}"),
        access,
        instructions: None,
    }
}

fn legacy_memory_binding(id: &str) -> String {
    serde_json::to_string(
        &awaken_provisioning_contract::test_support::fixture_legacy_handle(
            id,
            &awaken_provisioning_contract::test_support::FixtureHandleLocator {
                outputs_path: "/mnt/session/outputs".into(),
                physical_incarnation: format!("{id}:physical"),
            },
        ),
    )
    .unwrap()
}

pub(super) fn hibernated_session(id: &str, expires_at_unix_ms: u64) -> PersistedSession {
    let mut session = generated_session(id);
    let source_generation = session.environment.generation().unwrap();
    let generation = awaken_session_contract::SandboxGeneration::new(
        &awaken_session_types::SessionId::from(id),
        source_generation.created_at_unix_ms(),
        expires_at_unix_ms,
        source_generation.environment_fingerprint().to_owned(),
        source_generation.base_image_fingerprint().to_owned(),
    );
    let operation = awaken_session_contract::SessionEnvironmentOperation::new(
        "workspace",
        &awaken_session_types::SessionId::from(id),
        "suspend",
        &generation,
        0,
        None,
        None,
    );
    session.environment = awaken_session_contract::SessionEnvironmentState::Hibernated {
        checkpoint: awaken_provisioning_contract::SandboxCheckpointRef {
            id: "object".into(),
            format: "awaken-fs-tar-v1".into(),
            digest: "digest".into(),
            size_bytes: 10,
            created_at_unix_ms: 10,
            expires_at_unix_ms,
            environment_fingerprint: generation.environment_fingerprint().to_owned(),
            base_image_fingerprint: generation.base_image_fingerprint().to_owned(),
            excluded_mounts: Vec::new(),
            suspend_effect_id: operation.effect_id().to_owned(),
        },
        generation,
    };
    session
}

// Cause/effect design: C1=due Resident, C2/C3=quiescent, C4=current epoch,
// C5=checkpoint success, C6=termination success, C8=no terminal race,
// C9=repository owner scope. Decision rule R3 => E2 through each phase then E4;
// the byte adapter receives exact Workspace + creation time, both
// source-dependent calls receive the same physical source tuple, and replay in
// Hibernated emits no effect. The prepared disposal fence is covered by the
// adjacent two-stage artifact tests; this fake does not reconstruct source
// facts that the disposal API no longer accepts.
#[tokio::test]
async fn due_idle_environment_suspends_once_in_order() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), generated_session("suspend")).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("suspend"), 2_000)
        .await
        .unwrap();
    let settled = repo.get(&SessionId::from("suspend")).await.unwrap();
    let generation_id = settled
        .environment
        .generation()
        .expect("hibernated generation")
        .id()
        .to_owned();
    assert!(matches!(
        settled.environment,
        awaken_session_contract::SessionEnvironmentState::Hibernated { .. }
    ));
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("suspend"), 2_000)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);
    assert_eq!(
        *runtime.checkpoint_scopes.lock().unwrap(),
        [("workspace".into(), 2_000)]
    );
    assert_eq!(
        *runtime.source_tuples.lock().unwrap(),
        [
            (
                "quiesce",
                "create".into(),
                "source-binding".into(),
                generation_id.clone(),
            ),
            (
                "checkpoint",
                "create".into(),
                "source-binding".into(),
                generation_id,
            ),
        ],
        "R19/R20 exact physical source tuple reaches every source-dependent boundary"
    );
}

#[tokio::test]
async fn per_session_idle_suspend_override_drives_real_continuation_before_env_default() {
    // Cause/effect table (P0-1):
    // Environment frozen default is 600s (`checkpoint_after_secs = 600`), idle_since = 1_000ms.
    // Per-Session override sets `idle_suspend_after_secs = 30`.
    // - At now = 30_999ms (+29.999s): reconcile stays Resident, 0 quiesce/checkpoint effects.
    // - At now = 31_000ms (+30.000s, 570s BEFORE Env default): reconcile drives the real
    //   Quiesce -> Checkpoint -> PrepareSourceRelease -> DisposeSource -> Hibernated saga.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut session = generated_session("suspend-per-session-override");
    if let awaken_session_configuration_contract::SessionBaselineState::Frozen(ref mut baseline) =
        session.baseline
    {
        baseline.environment.idle_retention.checkpoint_after_secs = 600;
        baseline.environment.idle_retention.retention_secs = 3_600;
    }
    if let awaken_session_contract::SessionEnvironmentState::Resident {
        ref mut idle_since_unix_ms,
        ..
    } = session.environment
    {
        *idle_since_unix_ms = Some(1_000);
    }
    create(repo.as_ref(), session).await;

    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let id = SessionId::from("suspend-per-session-override");

    let snap = app
        .continuations
        .patch_session_retention(
            "workspace",
            &id,
            awaken_session_contract::SessionRetentionPolicyPatch::new(Some(Some(30)), None, None),
        )
        .await
        .expect("apply per-session suspend override");
    assert_eq!(snap.effective_idle_suspend_after_secs, Some(30));

    // T_due - 1ms: still Resident, zero effects.
    app.continuations
        .reconcile_environment_continuation(&id, 30_999)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 0);
    assert!(matches!(
        repo.get(&id).await.unwrap().environment,
        awaken_session_contract::SessionEnvironmentState::Resident { .. }
    ));

    // T_due (31_000ms): per-Session override drives full hibernation 570s before Env default.
    app.continuations
        .reconcile_environment_continuation(&id, 31_000)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);
    assert!(matches!(
        repo.get(&id).await.unwrap().environment,
        awaken_session_contract::SessionEnvironmentState::Hibernated { .. }
    ));
}

#[tokio::test]
async fn explicit_suspend_hibernates_before_idle_deadline_and_auto_restores_on_next_turn() {
    // Cause/effect decision table for explicit backend suspend:
    // E1 Resident idle session BEFORE its idle timer expires -> passive reconcile
    //    stays Resident (0 effects), while request_environment_suspend immediately
    //    drives Quiesce -> Checkpoint -> PrepareSourceRelease -> DisposeSource -> Hibernated;
    // E2 Repeating request_environment_suspend on Hibernated -> idempotent Ok(Hibernated), 0 effects;
    // E3 Next turn calls ensure_environment_resident -> Hibernated -> Restoring -> Resident (restores=1);
    // E4 Foreign workspace calling request_environment_suspend -> NotFound, 0 effects.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut session = generated_session("explicit-suspend");
    if let awaken_session_configuration_contract::SessionBaselineState::Frozen(ref mut baseline) =
        session.baseline
    {
        baseline.environment.idle_retention.checkpoint_after_secs = 600;
        baseline.environment.idle_retention.retention_secs = 3_600;
    }
    if let awaken_session_contract::SessionEnvironmentState::Resident {
        ref mut idle_since_unix_ms,
        ..
    } = session.environment
    {
        *idle_since_unix_ms = Some(1_500);
    }
    create(repo.as_ref(), session).await;

    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let id = SessionId::from("explicit-suspend");

    // E1a: passive idle reconciler must NOT suspend before the 600s deadline.
    app.continuations
        .reconcile_environment_continuation(&id, 2_000)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 0);
    assert_eq!(
        repo.get(&id).await.unwrap().environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Resident
    );

    // E4: foreign workspace is refused with NotFound and 0 effects.
    let foreign = app
        .continuations
        .request_environment_suspend("foreign-workspace", &id, 2_000)
        .await;
    assert!(matches!(foreign, Err(crate::SessionSuspendError::NotFound)));
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 0);

    // E1b: explicit backend suspend immediately transitions Resident -> Hibernated.
    let hibernated = app
        .continuations
        .request_environment_suspend("workspace", &id, 2_000)
        .await
        .expect("explicit suspend must hibernate idle Resident session");
    assert_eq!(
        hibernated.environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Hibernated
    );
    assert!(
        hibernated.environment.checkpoint().is_some(),
        "Hibernated session must carry verified checkpoint ref"
    );
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);

    // E2: idempotent replay while already Hibernated performs 0 extra effects.
    let replayed = app
        .continuations
        .request_environment_suspend("workspace", &id, 2_100)
        .await
        .expect("idempotent replay on Hibernated");
    assert_eq!(
        replayed.environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Hibernated
    );
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);

    // E3: next turn arriving via AI SDK / AG-UI / Managed automatically restores Resident.
    let restored = app
        .continuations
        .ensure_environment_resident(&id, 2_500)
        .await
        .expect("next turn must restore Hibernated session to Resident");
    assert_eq!(
        restored.environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Resident
    );
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn explicit_suspend_handles_restoring_faults_and_external_worker_boundaries() {
    // Non-happy-path decision table for explicit backend suspend:
    // F1 Restoring session -> Conflict with 0 quiesce/checkpoint effects;
    // F2 Quiesce failure -> Unavailable, keeps Suspending recoverable, retry converges to Hibernated;
    // F3 Checkpoint failure -> Unavailable, retains source without disposing (disposals=0), retry converges;
    // F4 External worker placement missing lease -> Conflict;
    // F5 External worker placement with unregistered worker lease -> Unavailable with 0 quiesce effects.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    let make_idle_session = |name: &str| {
        let mut session = generated_session(name);
        if let awaken_session_configuration_contract::SessionBaselineState::Frozen(ref mut base) =
            session.baseline
        {
            base.environment.idle_retention.checkpoint_after_secs = 600;
            base.environment.idle_retention.retention_secs = 3_600;
        }
        if let awaken_session_contract::SessionEnvironmentState::Resident {
            ref mut idle_since_unix_ms,
            ..
        } = session.environment
        {
            *idle_since_unix_ms = Some(1_500);
        }
        session
    };

    // F1: Hibernated -> inject restore crash -> session sits in Restoring -> suspend returns Conflict.
    let rest_id = SessionId::from("explicit-restoring");
    create(
        repo.as_ref(),
        hibernated_session("explicit-restoring", 10_000),
    )
    .await;
    runtime.fail_restore_once.store(true, Ordering::SeqCst);
    assert!(
        app.continuations
            .ensure_environment_resident(&rest_id, 2_000)
            .await
            .is_err()
    );
    assert_eq!(
        repo.get(&rest_id).await.unwrap().environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Restoring
    );
    let restoring_err = app
        .continuations
        .request_environment_suspend("workspace", &rest_id, 2_000)
        .await;
    assert!(matches!(
        restoring_err,
        Err(crate::SessionSuspendError::Conflict(_))
    ));
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 0);

    // F2: Quiesce failure -> Unavailable, stays recoverable in Suspending, retry converges to Hibernated.
    let q_id = SessionId::from("explicit-quiesce-fail");
    create(repo.as_ref(), make_idle_session("explicit-quiesce-fail")).await;
    runtime.fail_quiesce_once.store(true, Ordering::SeqCst);
    let q_err = app
        .continuations
        .request_environment_suspend("workspace", &q_id, 2_000)
        .await;
    assert!(matches!(
        q_err,
        Err(crate::SessionSuspendError::Unavailable(_))
    ));
    assert!(matches!(
        repo.get(&q_id).await.unwrap().environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Suspending(_)
    ));
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 0);
    let q_retry = app
        .continuations
        .request_environment_suspend("workspace", &q_id, 2_100)
        .await
        .expect("retry after quiesce failure must converge to Hibernated");
    assert_eq!(
        q_retry.environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Hibernated
    );
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);

    // F3: Checkpoint failure -> Unavailable, never disposes source before checkpoint, retry converges.
    let c_id = SessionId::from("explicit-checkpoint-fail");
    create(repo.as_ref(), make_idle_session("explicit-checkpoint-fail")).await;
    runtime.fail_checkpoint_once.store(true, Ordering::SeqCst);
    let c_err = app
        .continuations
        .request_environment_suspend("workspace", &c_id, 2_000)
        .await;
    assert!(matches!(
        c_err,
        Err(crate::SessionSuspendError::Unavailable(_))
    ));
    assert_eq!(
        runtime.disposals.load(Ordering::SeqCst),
        1,
        "failed checkpoint must never dispose the source sandbox"
    );
    let c_retry = app
        .continuations
        .request_environment_suspend("workspace", &c_id, 2_100)
        .await
        .expect("retry after checkpoint failure must converge to Hibernated");
    assert_eq!(
        c_retry.environment.step(),
        awaken_session_contract::SessionEnvironmentStep::Hibernated
    );
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 2);

    // F4: External worker placement without realization lease -> Conflict.
    let ext_no_lease_id = SessionId::from("explicit-ext-no-lease");
    let mut ext_no_lease = externally_placed(make_idle_session("explicit-ext-no-lease"));
    ext_no_lease.realization = None;
    create(repo.as_ref(), ext_no_lease).await;
    let no_lease_err = app
        .continuations
        .request_environment_suspend("workspace", &ext_no_lease_id, 2_000)
        .await;
    assert!(matches!(
        no_lease_err,
        Err(crate::SessionSuspendError::Conflict(_))
    ));

    // F5: External worker placement with lease whose worker is not registered -> Unavailable (0 quiesces).
    let ext_offline_id = SessionId::from("explicit-ext-offline");
    let mut ext_offline = externally_placed(make_idle_session("explicit-ext-offline"));
    ext_offline.realization = Some(crate::session_resource::SessionRealizationLease {
        owner: "worker-offline".into(),
        runtime_incarnation: "inc-offline".into(),
        epoch: 1,
        expires_at_unix_ms: 90_000,
    });
    create(repo.as_ref(), ext_offline).await;
    let quiesces_before = runtime.quiesces.load(Ordering::SeqCst);
    let offline_err = app
        .continuations
        .request_environment_suspend("workspace", &ext_offline_id, 2_000)
        .await;
    assert!(matches!(
        offline_err,
        Err(crate::SessionSuspendError::Unavailable(_))
    ));
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), quiesces_before);
}

#[tokio::test]
async fn suspend_admission_reuses_the_closed_memory_evidence_decision() {
    // Admission cause/effect table (the detailed None/Some matrix is owned by
    // the neutral contract test): A1 active RW + legacy None => remain Resident
    // and zero Runtime effect; A2 pending Memory generation => remain Resident
    // because no single active input/evidence join exists; A3 active RO +
    // legacy None => no write-back obligation, so the ordinary suspend saga may
    // proceed. Explicit Some([]), exact RO Copy, RW Copy, and foreign evidence
    // are delegated unchanged to the same contract wrapper (rules C5-C8).
    for (id, mut session, should_suspend) in {
        let mut legacy_rw = generated_session("memory-legacy-rw");
        legacy_rw.resources = awaken_session_contract::SessionResourceState::from_active(
            crate::session_resource::ResolvedSessionResources::try_new(
                vec![memory_input(
                    "rw",
                    awaken_resource_contract::ResourceAccess::ReadWrite,
                )],
                Vec::new(),
            )
            .unwrap(),
        );
        if let awaken_session_contract::SessionEnvironmentState::Resident { binding, .. } =
            &mut legacy_rw.environment
        {
            *binding = legacy_memory_binding("memory-legacy-rw");
        }

        let mut pending = generated_session("memory-pending");
        pending.resources.pending = Some(
            crate::session_resource::ResolvedSessionResources::try_new(
                vec![memory_input(
                    "pending",
                    awaken_resource_contract::ResourceAccess::ReadOnly,
                )],
                Vec::new(),
            )
            .unwrap(),
        );

        let mut legacy_ro = generated_session("memory-legacy-ro");
        legacy_ro.resources = awaken_session_contract::SessionResourceState::from_active(
            crate::session_resource::ResolvedSessionResources::try_new(
                vec![memory_input(
                    "ro",
                    awaken_resource_contract::ResourceAccess::ReadOnly,
                )],
                Vec::new(),
            )
            .unwrap(),
        );
        if let awaken_session_contract::SessionEnvironmentState::Resident { binding, .. } =
            &mut legacy_ro.environment
        {
            *binding = legacy_memory_binding("memory-legacy-ro");
        }

        [
            ("memory-legacy-rw", legacy_rw, false),
            ("memory-pending", pending, false),
            ("memory-legacy-ro", legacy_ro, true),
        ]
    } {
        let repo = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        session.session_id = id.into();
        create(repo.as_ref(), session).await;
        let runtime = Arc::new(ContinuationRuntime::default());
        let app = application_with_runtime(
            runtime.clone(),
            repo.clone(),
            Arc::new(RecordingEnvironmentSource::default()),
        );
        let result = app
            .continuations
            .reconcile_environment_continuation(&SessionId::from(id), 2_000)
            .await;
        if should_suspend {
            result.expect("A3 RO suspension");
            assert!(matches!(
                repo.get(&SessionId::from(id)).await.unwrap().environment,
                awaken_session_contract::SessionEnvironmentState::Hibernated { .. }
            ));
            assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1, "A3");
        } else {
            assert!(result.is_err(), "A1/A2");
            assert!(matches!(
                repo.get(&SessionId::from(id)).await.unwrap().environment,
                awaken_session_contract::SessionEnvironmentState::Resident { .. }
            ));
            assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 0, "A1/A2");
            assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 0, "A1/A2");
            assert_eq!(runtime.disposals.load(Ordering::SeqCst), 0, "A1/A2");
        }
    }
}

#[tokio::test]
async fn quiescence_requests_the_exact_durable_mcp_generation_set() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut session = generated_session("suspend-with-mcp");
    let generation = add_acknowledged_active_mcp(&mut session, "browser", 3);
    create(repo.as_ref(), session).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    // Cause/effect decision table:
    // | Rule | Durable Active set | Phase | Effect |
    // | D1 | exact browser generation | Quiescing | pass exact set to Runtime; CAS clears only publication ack |
    // | D2 | same durable generation | Hibernated | direct/scan realization is NotReady and performs no effect |
    // | D3 | same durable generation | restored Resident | existing Stage -> Publish -> ack protocol reprojects it |
    // This prevents an empty/partial process-local projection from becoming the
    // desired ownership authority, while H22 in the Runtime-host suite proves
    // the same exact Stage rebuilds a quiescence-created Removed tombstone.
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("suspend-with-mcp"), 2_000)
        .await
        .unwrap();
    assert_eq!(
        runtime.expected_mcp_generations.lock().unwrap().as_slice(),
        [vec![generation.clone()]],
        "D1 exact active set"
    );
    let hibernated = repo
        .get(&SessionId::from("suspend-with-mcp"))
        .await
        .unwrap();
    assert!(
        matches!(
            hibernated.environment,
            awaken_session_contract::SessionEnvironmentState::Hibernated { .. }
        ),
        "D1"
    );
    assert!(
        !hibernated.mcp.attachments[0].publication_acknowledged,
        "D1 quiescence CAS requires reprojection"
    );

    let target = awaken_session_execution_contract::SessionRealizationTarget {
        owner: "worker-a".into(),
        runtime_incarnation: "worker-a/boot-1".into(),
        lease_expires_at_unix_ms: u64::MAX,
        reassign_existing_lease: false,
    };
    assert!(
        matches!(
            awaken_session_execution_contract::SessionRealizationControl::begin_session_realization(
                app.realizations.as_ref(),
                awaken_session_execution_contract::BeginSessionRealization {
                    expected_resources: None,
                    session_id: "suspend-with-mcp".into(),
                    target: target.clone(),
                },
            )
            .await,
            Err(awaken_session_execution_contract::SessionRealizationControlFailure::NotReady)
        ),
        "D2 direct realization gate"
    );
    let scan = app.realizations.reconcile_session_realizations().await;
    assert!(scan.settled.is_empty(), "D2 scan gate");
    assert!(scan.failures.is_empty(), "D2 scan gate");
    assert!(
        !repo
            .get(&SessionId::from("suspend-with-mcp"))
            .await
            .unwrap()
            .mcp
            .attachments[0]
            .publication_acknowledged,
        "D2 no early publication"
    );

    let restored = app
        .continuations
        .ensure_environment_resident(&SessionId::from("suspend-with-mcp"), 2_000)
        .await
        .unwrap();
    // D3 retains the content generation and rebinds its projection to the
    // newly admitted physical target's grant, not the disposed source owner.
    let restored_lease = restored.realization.as_ref().unwrap();
    let target = awaken_session_execution_contract::SessionRealizationTarget {
        owner: restored_lease.owner.clone(),
        runtime_incarnation: restored_lease.runtime_incarnation.clone(),
        lease_expires_at_unix_ms: restored_lease.expires_at_unix_ms,
        reassign_existing_lease: false,
    };
    let staged =
        awaken_session_execution_contract::SessionRealizationControl::begin_session_realization(
            app.realizations.as_ref(),
            awaken_session_execution_contract::BeginSessionRealization {
                expected_resources: None,
                session_id: "suspend-with-mcp".into(),
                target,
            },
        )
        .await
        .expect("D3 restored Resident may reproject");
    let awaken_session_execution_contract::SessionRealizationAction::Stage {
        prepare_session,
        mcp_stages,
    } = staged.action
    else {
        panic!("D3 expected Stage")
    };
    assert!(!prepare_session, "D3 reuses the restored Environment");
    assert_eq!(mcp_stages.len(), 1, "D3 exact Stage");
    let request = &mcp_stages[0];
    assert_eq!(
        request.generation.generation(),
        generation.generation(),
        "D3 unchanged MCP content witness"
    );
    assert_eq!(
        request.generation.lease_epoch().get(),
        restored_lease.epoch,
        "D3 new physical grant"
    );
    let generation = request.generation.clone();
    let receipt = crate::session_mcp::McpRealizationReceipt {
        generation: request.generation.clone(),
        realization_id: request.realization_id.clone(),
        selected_plaintext_holder: request.selected_plaintext_holder.clone(),
        actual_realization_kind: None,
        receipt_fingerprint: request.fingerprint(),
    };
    let published =
        awaken_session_execution_contract::SessionRealizationControl::activate_session_realization(
            app.realizations.as_ref(),
            awaken_session_execution_contract::ActivateSessionRealization {
                session_id: "suspend-with-mcp".into(),
                lease: staged.authority.lease.clone(),
                prepared_resource_revision: None,
                mcp_receipts: vec![receipt],
            },
        )
        .await
        .expect("D3 staged generation is publishable");
    let awaken_session_execution_contract::SessionRealizationAction::Publish { publish, drain } =
        published.action
    else {
        panic!("D3 expected Publish")
    };
    assert_eq!(
        publish.as_slice(),
        std::slice::from_ref(&generation),
        "D3 exact Publish"
    );
    assert!(drain.is_empty(), "D3");
    let completed =
        awaken_session_execution_contract::SessionRealizationControl::acknowledge_session_realization(
            app.realizations.as_ref(),
            awaken_session_execution_contract::AcknowledgeSessionRealization {
                continuation: None,
                session_id: "suspend-with-mcp".into(),
                lease: staged.authority.lease,
                published: vec![generation],
                drained: Vec::new(),
            },
        )
        .await
        .expect("D3 publication acknowledgement");
    assert!(
        matches!(
            completed.action,
            awaken_session_execution_contract::SessionRealizationAction::Complete
        ),
        "D3"
    );
    assert!(
        repo.get(&SessionId::from("suspend-with-mcp"))
            .await
            .unwrap()
            .mcp
            .attachments[0]
            .publication_acknowledged,
        "D3 reacknowledged"
    );
}

#[tokio::test]
async fn continuation_phases_gate_direct_and_recovery_realization_effects() {
    // Cause graph: an Active generation needs reprojection (C1), while the
    // Environment is Suspending, Hibernated, or Restoring (C2). Both a direct
    // phase command and the recovery scan (C3) must share one gate. Effect E1:
    // NotReady/no settled scan/no aggregate mutation and therefore no early
    // Stage or Publish. Resident-after-restore -> Stage is covered by D3 above.
    //
    // | Rule | Environment | Direct begin | Recovery scan | Effect |
    // |---|---|---|---|---|
    // | G1 | Suspending | NotReady | skip | E1 |
    // | G2 | Hibernated | NotReady | skip | E1 |
    // | G3 | Restoring | NotReady | skip | E1 |
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    for (rule, mut session) in [
        ("G1", generated_session("gate-suspending")),
        ("G2", hibernated_session("gate-hibernated", 100_000)),
        ("G3", hibernated_session("gate-restoring", 100_000)),
    ] {
        add_acknowledged_active_mcp(&mut session, "browser", 3);
        session.mcp.attachments[0].publication_acknowledged = false;
        let session_id = session.session_id.clone();
        let activity_epoch = session.activity_epoch;
        let realization = session.realization.clone();
        match rule {
            "G1" => {
                session
                    .environment
                    .begin_suspend("workspace", &session_id, activity_epoch, realization)
                    .unwrap();
            }
            "G3" => {
                session
                    .environment
                    .begin_restore(
                        "workspace",
                        &session_id,
                        activity_epoch + 1,
                        realization,
                        1_000,
                    )
                    .unwrap();
            }
            _ => {}
        }
        create(repo.as_ref(), session).await;
    }
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime,
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    let target = awaken_session_execution_contract::SessionRealizationTarget {
        owner: "worker-a".into(),
        runtime_incarnation: "worker-a/boot-1".into(),
        lease_expires_at_unix_ms: u64::MAX,
        reassign_existing_lease: false,
    };
    for (rule, session_id) in [
        ("G1", "gate-suspending"),
        ("G2", "gate-hibernated"),
        ("G3", "gate-restoring"),
    ] {
        let before = repo.get(&SessionId::from(session_id)).await.unwrap();
        assert!(
            matches!(
                awaken_session_execution_contract::SessionRealizationControl::begin_session_realization(
                    app.realizations.as_ref(),
                    awaken_session_execution_contract::BeginSessionRealization {
                        expected_resources: None,
                        session_id: session_id.into(),
                        target: target.clone(),
                    },
                )
                .await,
                Err(awaken_session_execution_contract::SessionRealizationControlFailure::NotReady)
            ),
            "{rule}/E1 direct"
        );
        assert_eq!(
            repo.get(&SessionId::from(session_id)).await.unwrap(),
            before,
            "{rule}/E1"
        );
    }
    let scan = app.realizations.reconcile_session_realizations().await;
    assert!(scan.settled.is_empty(), "G1-G3/E1 scan");
    assert!(scan.failures.is_empty(), "G1-G3/E1 scan");
    for (rule, session_id) in [
        ("G1", "gate-suspending"),
        ("G2", "gate-hibernated"),
        ("G3", "gate-restoring"),
    ] {
        assert!(
            !repo
                .get(&SessionId::from(session_id))
                .await
                .unwrap()
                .mcp
                .attachments[0]
                .publication_acknowledged,
            "{rule}/E1 no publication"
        );
    }
}

#[tokio::test]
async fn inexact_quiescence_receipts_leave_the_complete_root_unchanged() {
    // Cause graph: a committed Quiescing root owns two exact Active MCP
    // generations (C1); Runtime returns a partial, foreign, or duplicate set
    // (C2). Effect E1: receipt rejection leaves both Environment phase and MCP
    // publication truth byte-for-byte unchanged; no Uploading CAS is emitted.
    //
    // | Rule | Runtime generation set | Effect |
    // |---|---|---|
    // | X1 | partial | E1 |
    // | X2 | foreign | E1 |
    // | X3 | duplicate | E1 |
    for rule in ["X1", "X2", "X3"] {
        let session_id = format!("quiescence-{rule}");
        let mut session = generated_session(&session_id);
        add_acknowledged_active_mcp(&mut session, "alpha", 1);
        add_acknowledged_active_mcp(&mut session, "beta", 2);
        session
            .environment
            .begin_suspend(
                "workspace",
                &awaken_session_types::SessionId::from(session_id.as_str()),
                session.activity_epoch,
                session.realization.clone(),
            )
            .unwrap();
        let expected = session
            .mcp
            .active_generation_refs(&awaken_session_types::SessionId::from(session_id.as_str()))
            .expect("valid fixture Active set");
        let asserted = match rule {
            "X1" => expected[..1].to_vec(),
            "X2" => {
                let mut foreign = expected.clone();
                foreign[0] = foreign[0]
                    .with_persisted(|w| w.session_id = "foreign-session".into())
                    .unwrap();
                foreign
            }
            "X3" => vec![expected[0].clone(), expected[0].clone()],
            _ => unreachable!(),
        };
        let repo = Arc::new(
            awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
                .await
                .unwrap(),
        );
        create(repo.as_ref(), session).await;
        let before = repo.get(&SessionId::from(&session_id)).await.unwrap();
        let runtime = Arc::new(ContinuationRuntime::default());
        *runtime.quiescence_mcp_override.lock().unwrap() = Some(asserted);
        let app = application_with_runtime(
            runtime,
            repo.clone(),
            Arc::new(RecordingEnvironmentSource::default()),
        );
        assert!(
            app.continuations
                .reconcile_environment_continuation(&SessionId::from(&session_id), 2_000)
                .await
                .is_err(),
            "{rule}/E1"
        );
        assert_eq!(
            repo.get(&SessionId::from(session_id)).await.unwrap(),
            before,
            "{rule}/E1"
        );
    }
}

#[tokio::test]
async fn checkpoint_release_artifact_authorization_is_exact_root_truth() {
    // Root authorization table: C1 nonterminal ReadyToDispose + exact operation
    // + current realization => canonical Workspace; C2 altered operation/lease
    // => StaleOwnership; C3 Resident/Uploading/Hibernated or terminal takeover
    // => NotReady/Terminal. The read grants no receipt or state transition.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut session = generated_session("checkpoint-artifact-auth");
    session.realization = Some(crate::session_resource::SessionRealizationLease {
        owner: "worker".into(),
        runtime_incarnation: "worker:boot".into(),
        epoch: 7,
        expires_at_unix_ms: u64::MAX,
    });
    create(repo.as_ref(), session).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_prepare_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime,
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("checkpoint-artifact-auth"), 2_000)
            .await
            .is_err(),
        "C1 fixture stops at ReadyToDispose"
    );
    let ready = repo
        .get(&SessionId::from("checkpoint-artifact-auth"))
        .await
        .unwrap();
    let awaken_session_contract::SessionEnvironmentState::Suspending { operation, .. } =
        &ready.environment
    else {
        panic!("C1 fixture is not suspending")
    };
    assert_eq!(
        awaken_session_execution_contract::SessionCheckpointArtifactControl::authorize_checkpoint_release_artifact_effect(
            app.resource_effect_authorization().as_ref(),
            &SessionId::from("checkpoint-artifact-auth"),
            operation,
        )
        .await,
        Ok("workspace".into()),
        "C1"
    );
    let mut stale = operation.clone();
    // C2 keeps the same stale imported operation and exact StaleOwnership
    // rejection; recomputing a valid identity would erase this counterexample.
    let mut wire = serde_json::to_value(&stale).expect("operation fixture");
    wire["effect_id"] = serde_json::json!(format!("{}-stale", stale.effect_id()));
    stale = serde_json::from_value(wire).expect("stale operation fixture");
    assert_eq!(
        awaken_session_execution_contract::SessionCheckpointArtifactControl::authorize_checkpoint_release_artifact_effect(
            app.resource_effect_authorization().as_ref(),
            &SessionId::from("checkpoint-artifact-auth"),
            &stale,
        )
        .await,
        Err(awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership),
        "C2"
    );

    let resident_repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut resident = generated_session("checkpoint-artifact-not-ready");
    resident.realization = ready.realization.clone();
    create(resident_repo.as_ref(), resident).await;
    let resident_app = application_with_runtime(
        Arc::new(ContinuationRuntime::default()),
        resident_repo,
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert_eq!(
        awaken_session_execution_contract::SessionCheckpointArtifactControl::authorize_checkpoint_release_artifact_effect(
            resident_app.resource_effect_authorization().as_ref(),
            &SessionId::from("checkpoint-artifact-not-ready"),
            operation,
        )
        .await,
        Err(awaken_session_execution_contract::SessionRealizationControlFailure::NotReady),
        "C3"
    );

    // C4/C5 root clock liveness under monotonic renewal:
    // original operation lease expires at 10_000, root is renewed to 25_000.
    // At clock=15_000 (past asserted, before current): authorized!
    // At clock=25_000 (current root expired): StaleOwnership!
    let timed_clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
    let timed_repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut timed = generated_session("checkpoint-artifact-clock");
    let original_lease = crate::session_resource::SessionRealizationLease {
        owner: "worker".into(),
        runtime_incarnation: "worker:boot".into(),
        epoch: 7,
        expires_at_unix_ms: 10_000,
    };
    timed.realization = Some(original_lease.clone());
    create(timed_repo.as_ref(), timed).await;
    let timed_runtime = Arc::new(ContinuationRuntime::default());
    timed_runtime
        .fail_prepare_once
        .store(true, Ordering::SeqCst);
    let timed_probe = Arc::new(crate::ExecutionObservationProbe::default());
    let timed_app = configured_application(
        timed_runtime,
        crate::SessionPersistence::new(timed_repo.clone(), timed_clock.clone()),
        Arc::new(RecordingEnvironmentSource::default()),
        SessionApplicationConfiguration::default(),
        None,
        crate::SessionExecutionAdmission::new(
            timed_probe.clone(),
            Arc::new(RecordingWorkerObservations::default()),
            timed_probe,
        ),
    );
    assert!(
        timed_app
            .continuations
            .reconcile_environment_continuation(
                &SessionId::from("checkpoint-artifact-clock"),
                2_000
            )
            .await
            .is_err()
    );
    let ready_timed = timed_repo
        .get(&SessionId::from("checkpoint-artifact-clock"))
        .await
        .unwrap();
    let awaken_session_contract::SessionEnvironmentState::Suspending {
        operation: timed_op,
        ..
    } = &ready_timed.environment
    else {
        panic!("timed fixture is not suspending")
    };
    // Renew root lease from 10_000 -> 25_000 while operation retains 10_000.
    timed_clock.set(6_000);
    awaken_session_execution_contract::SessionRealizationControl::renew_session_realization(
        timed_app.realizations.as_ref(),
        awaken_session_execution_contract::RenewSessionRealization {
            session_id: SessionId::from("checkpoint-artifact-clock"),
            asserted_lease: original_lease,
            requested_expires_at_unix_ms: 25_000,
        },
    )
    .await
    .unwrap();
    // Cross original asserted expiry (10_000) while current root (25_000) is live.
    timed_clock.set(15_000);
    assert_eq!(
        awaken_session_execution_contract::SessionCheckpointArtifactControl::authorize_checkpoint_release_artifact_effect(
            timed_app.resource_effect_authorization().as_ref(),
            &SessionId::from("checkpoint-artifact-clock"),
            timed_op,
        )
        .await,
        Ok("workspace".into()),
        "C4 expired asserted + live renewed current root must authorize"
    );
    // Advance clock to current root expiry (25_000) -> must reject StaleOwnership.
    timed_clock.set(25_000);
    assert_eq!(
        awaken_session_execution_contract::SessionCheckpointArtifactControl::authorize_checkpoint_release_artifact_effect(
            timed_app.resource_effect_authorization().as_ref(),
            &SessionId::from("checkpoint-artifact-clock"),
            timed_op,
        )
        .await,
        Err(awaken_session_execution_contract::SessionRealizationControlFailure::StaleOwnership),
        "C5 expired current root must reject"
    );
}

// Cause/effect design: C1=upload failure after Quiescing committed at T1;
// C2=retry supervisor observes T2>T1. FMECA crash window U1 => E3 source
// retained in Uploading; retry reuses the stable operation and its exact T1
// object metadata, then reaches E4 without repeating quiescence, creating a
// second logical checkpoint, or disposing early.
#[tokio::test]
async fn checkpoint_failure_retains_source_and_retries_from_committed_phase() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), generated_session("retry")).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_checkpoint_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("retry"), 2_000)
            .await
            .is_err()
    );
    let pending = repo.get(&SessionId::from("retry")).await.unwrap();
    assert!(matches!(
        pending.environment,
        awaken_session_contract::SessionEnvironmentState::Suspending {
            suspend_phase: awaken_session_contract::SuspendPhase::Uploading,
            ..
        }
    ));
    assert_eq!(pending.environment.binding(), Some("source-binding"));
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 0);
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("retry"), 3_000)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);
    assert_eq!(
        *runtime.checkpoint_scopes.lock().unwrap(),
        [("workspace".into(), 2_000), ("workspace".into(), 2_000)]
    );
}

// Cause/effect design: C3=quiescence effect fails before receipt; rule R6 =>
// E3 keep Quiescing and the live source. Retry repeats only quiescence, then
// proceeds through checkpoint/dispose once.
#[tokio::test]
async fn quiescence_failure_retains_resident_source_for_retry() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), generated_session("quiesce-retry")).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_quiesce_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("quiesce-retry"), 2_000)
            .await
            .is_err()
    );
    assert!(matches!(
        repo.get(&SessionId::from("quiesce-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Suspending {
            suspend_phase: awaken_session_contract::SuspendPhase::Quiescing,
            ..
        }
    ));
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 0);
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("quiesce-retry"), 2_000)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 2);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);
}

// Source-release decision table: C1 prep fails after checkpoint => retain
// ReadyToDispose, disposal zero; C2 prep succeeds and its root CAS is durable
// but physical disposal fails => retain Disposing; C3 retry from Disposing =>
// never repeat checkpoint or live preparation, replay only exact disposal.
// These rules make total source absence meaningful only after the durable prep
// phase and close the response-loss window between provider delete and root CAS.
// C4 a higher-epoch realization takes over durable Disposing => retain A and
// its preparation fingerprint, use current B, and keep one physical operation.
#[tokio::test]
async fn disposal_failure_retries_without_recheckpointing() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), generated_session("dispose-retry")).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_dispose_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("dispose-retry"), 2_000)
            .await
            .is_err()
    );
    assert!(matches!(
        repo.get(&SessionId::from("dispose-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Suspending {
            suspend_phase: awaken_session_contract::SuspendPhase::Disposing,
            checkpoint: Some(_),
            ..
        }
    ));
    let mut failed_over = repo.get(&SessionId::from("dispose-retry")).await.unwrap();
    failed_over.realization = Some(crate::session_resource::SessionRealizationLease {
        owner: "continuation-worker-b".into(),
        runtime_incarnation: "continuation-runtime-b".into(),
        epoch: 5,
        expires_at_unix_ms: 100_000,
    });
    let _fixture = app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            awaken_session_contract::SessionAggregate::try_from(failed_over)
                .expect("valid test snapshot"),
            "test-continuation-disposal-failover",
            Vec::new(),
        )
        .await
        .unwrap();
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("dispose-retry"), 2_000)
        .await
        .unwrap();
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 2);
    let authorizations = runtime.disposal_authorizations.lock().unwrap();
    assert_eq!(authorizations.len(), 2, "C4 two delivery attempts");
    assert_eq!(
        authorizations[0].prepared_effect_fence(),
        authorizations[1].prepared_effect_fence(),
        "C4 immutable A",
    );
    assert_eq!(
        authorizations[0].preparation_fingerprint(),
        authorizations[1].preparation_fingerprint(),
        "C4 immutable preparation",
    );
    assert_eq!(
        authorizations[0].effect_fence().operation_id(),
        authorizations[1].effect_fence().operation_id(),
        "C4 one physical operation",
    );
    assert_eq!(authorizations[0].effect_fence().epoch(), 4, "C4 A delivery");
    assert_eq!(authorizations[1].effect_fence().epoch(), 5, "C4 B takeover");
}

#[tokio::test]
async fn preparation_response_loss_persists_the_exact_renewed_fence() {
    // Exact-preparation cause/effect table:
    // | Rule | suspend A0 | aggregate lease at prep | prep CAS/result | successor | Effect |
    // | P1 | epoch4 expiry100k | same generation expiry200k | commit then reported conflict | none | durable Disposing stores A=200k, not guessed A0 |
    // | P2 | P1 durable | unchanged | response-loss retry | epoch5 B | zero live re-prep; one physical id uses persisted A + current B |
    // Constraints: root admits the receipt only when its current generation
    // authorizes the embedded preparation lease; the Runtime never rebuilds A
    // from the mutable slot or the older suspend operation.
    let durable = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let repo = Arc::new(FaultingSessionRepository::new(durable));
    let mut session = generated_session("prep-response-loss");
    // P1 exercises exact logical fences, not a new runtime time grant.
    session.realization.as_mut().unwrap().expires_at_unix_ms = 100_000;
    create(repo.as_ref(), session).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_checkpoint_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("prep-response-loss"), 2_000)
            .await
            .is_err(),
        "P1 stop after the suspend operation freezes A0",
    );
    let mut renewed = repo
        .get(&SessionId::from("prep-response-loss"))
        .await
        .unwrap();
    renewed.realization.as_mut().unwrap().expires_at_unix_ms = 200_000;
    let _fixture = app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            awaken_session_contract::SessionAggregate::try_from(renewed)
                .expect("valid test snapshot"),
            "test-renew-before-source-preparation",
            Vec::new(),
        )
        .await
        .unwrap();
    repo.commit_then_conflict_once("environment-source-release-prepared");
    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("prep-response-loss"), 2_000)
            .await
            .is_err(),
        "P1 aggregate commit succeeded but its response was lost",
    );

    let mut disposing = repo
        .get(&SessionId::from("prep-response-loss"))
        .await
        .unwrap();
    let awaken_session_contract::SessionEnvironmentState::Suspending {
        operation,
        suspend_phase: awaken_session_contract::SuspendPhase::Disposing,
        source_release_preparation: Some(prepared),
        ..
    } = &disposing.environment
    else {
        panic!("P1 durable preparation survives response loss")
    };
    assert_eq!(
        operation.realization().unwrap().expires_at_unix_ms,
        100_000,
        "P1 immutable suspend A0",
    );
    assert_eq!(
        prepared.preparation().lease().expires_at_unix_ms,
        200_000,
        "P1 exact renewed preparation A",
    );
    disposing.realization = Some(crate::session_resource::SessionRealizationLease {
        owner: "continuation-worker-b".into(),
        runtime_incarnation: "continuation-runtime-b".into(),
        epoch: 5,
        expires_at_unix_ms: 300_000,
    });
    let _fixture = app
        .mutations
        .commit_session_snapshot_with_outcome(
            "workspace",
            awaken_session_contract::SessionAggregate::try_from(disposing)
                .expect("valid test snapshot"),
            "test-prepared-source-disposal-failover",
            Vec::new(),
        )
        .await
        .unwrap();
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("prep-response-loss"), 2_000)
        .await
        .unwrap();

    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 1, "P2");
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1, "P2");
    let authorizations = runtime.disposal_authorizations.lock().unwrap();
    assert_eq!(authorizations.len(), 1, "P2");
    assert_eq!(
        authorizations[0]
            .prepared_effect_fence()
            .expires_at_unix_ms(),
        200_000,
        "P2 persisted A",
    );
    assert_eq!(authorizations[0].effect_fence().epoch(), 5, "P2 current B");
}

#[tokio::test]
async fn preparation_failure_has_zero_physical_disposal_and_retries_before_disposing() {
    // C1 exact ReadyToDispose + preparation failure => E1 retain source and
    // checkpoint, E2 zero physical disposal; C2 retry => E3 one more prep,
    // durable Disposing, then one disposal and Hibernated. Checkpoint remains
    // single and no caller can collapse prep+delete into one authority edge.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), generated_session("prepare-retry")).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_prepare_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .reconcile_environment_continuation(&SessionId::from("prepare-retry"), 2_000)
            .await
            .is_err(),
        "C1",
    );
    assert!(matches!(
        repo.get(&SessionId::from("prepare-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Suspending {
            suspend_phase: awaken_session_contract::SuspendPhase::ReadyToDispose,
            checkpoint: Some(_),
            ..
        }
    ));
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 1, "E1");
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 0, "E2");

    app.continuations
        .reconcile_environment_continuation(&SessionId::from("prepare-retry"), 2_000)
        .await
        .unwrap();
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1, "E3");
    assert_eq!(runtime.preparations.load(Ordering::SeqCst), 2, "E3");
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1, "E3");
    assert!(matches!(
        repo.get(&SessionId::from("prepare-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Hibernated { .. }
    ));
}

// Restore-to-projection cause/effect graph: C1 the durable Environment is
// Hibernated with a live exact realization lease; C2 restore returns the exact
// receipt; C3 the root CAS commits Resident; C4 the same driving boundary is
// replayed after Resident. Effects: E1 one stable physical restore; E2 only
// after C3, install the complete committed projection through Realization with
// prepare_session=true and the exact current lease; E3 C4 idempotently repeats
// that one projection/adoption path without another restore or Environment.
//
// | Rule | durable phase | restore | Resident CAS | driving replay | Effect |
// | R1 | Hibernated | succeeds | succeeds | no | E1 + E2 |
// | R2 | Resident | n/a | already committed | yes | E3 |
#[tokio::test]
async fn driving_ingress_restores_once_before_activity() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), hibernated_session("restore", 100_000)).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    app.continuations
        .ensure_environment_resident(&SessionId::from("restore"), 1_000)
        .await
        .unwrap();
    let restored = repo.get(&SessionId::from("restore")).await.unwrap();
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1, "R1/E1");
    assert_eq!(
        restored.environment.binding(),
        Some("restored-binding"),
        "R1/E2 durable Resident precedes projection success",
    );
    {
        let installs = runtime.projection_installs.lock().unwrap();
        assert_eq!(installs.len(), 2, "R1 authority then Resident");
        assert!(
            matches!(
                installs[0].1.environment,
                awaken_session_contract::SessionEnvironmentState::Restoring { .. }
            ),
            "R1 committed target intent installed before Restore"
        );
        assert!(
            matches!(
                &installs[0].2,
                awaken_session_execution_contract::SessionProjectionInstallMode::Realization {
                    prepare_session: false,
                    ..
                }
            ),
            "R1 authority-only mode"
        );
        let installs = &installs[1..];
        assert_eq!(installs[0].0, "restore", "R1/E2 exact Session");
        assert_eq!(installs[0].1.environment, restored.environment, "R1/E2");
        assert_eq!(installs[0].1.revision, restored.revision, "R1/E2");
        assert!(
            matches!(
                &installs[0].2,
                awaken_session_execution_contract::SessionProjectionInstallMode::Realization {
                    lease,
                    prepare_session: true,
                } if Some(&lease.lease) == restored.realization.as_ref()
            ),
            "R1/E2 exact current lease and adoption mode",
        );
    }
    assert_eq!(
        runtime.adoptions.lock().unwrap().as_slice(),
        [("agent".into(), "restore".into(), "restored-binding".into())],
        "R1/E2 exact Resident binding is adopted before handoff succeeds",
    );
    app.continuations
        .ensure_environment_resident(&SessionId::from("restore"), 1_000)
        .await
        .unwrap();
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1, "R2/E3");
    assert_eq!(
        runtime.projection_attempts.load(Ordering::SeqCst),
        3,
        "R2/E3"
    );
    app.activities
        .begin_activity(&SessionId::from("restore"))
        .await
        .unwrap();
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1, "R2/E3");
    assert_eq!(
        runtime.projection_attempts.load(Ordering::SeqCst),
        4,
        "R2/E3"
    );
}

// Failure decision table: C1 restore fails while the root is Restoring; C2
// restore succeeds and Resident commits; C3 the post-CAS adoption fails.
// Effects: E1 C1 retains Restoring with its authority-only projection and no
// adoption; E2 C2+C3 retains durable Resident with no successful Resident
// adoption; E3 a later
// Resident ensure retries the same complete projection without restoring again.
//
// | Rule | restore | durable state after call | projection | Effect |
// | F1 | fails | Restoring | authority only, no adoption | E1 |
// | F2 | succeeds | Resident | exact adoption fails once | E2 |
// | F3 | not repeated | Resident | succeeds on retry | E3 |
#[tokio::test]
async fn restore_failure_retries_the_committed_restore_operation() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), hibernated_session("restore-retry", 100_000)).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_restore_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .ensure_environment_resident(&SessionId::from("restore-retry"), 1_000)
            .await
            .is_err()
    );
    assert!(matches!(
        repo.get(&SessionId::from("restore-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Restoring { .. }
    ));
    assert_eq!(
        runtime.projection_attempts.load(Ordering::SeqCst),
        1,
        "F1/E1 target authority installed, no Resident adoption",
    );
    app.continuations
        .ensure_environment_resident(&SessionId::from("restore-retry"), 1_000)
        .await
        .unwrap();
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 2, "F1 retry");
    assert_eq!(
        runtime.projection_attempts.load(Ordering::SeqCst),
        3,
        "F1 retry: authority twice, Resident once"
    );
    assert_eq!(
        repo.get(&SessionId::from("restore-retry"))
            .await
            .unwrap()
            .environment
            .binding(),
        Some("restored-binding")
    );
}

#[tokio::test]
async fn resident_projection_failure_retries_without_restoring_again() {
    // This is F2/F3 from the adjacent decision table. The failed Runtime call
    // occurs after the root is already Resident, making that durable phase the
    // sole retry fact; no projection receipt, slot flag, or resume queue exists.
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(
        repo.as_ref(),
        hibernated_session("projection-retry", 100_000),
    )
    .await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_adopt_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    assert!(
        app.continuations
            .ensure_environment_resident(&SessionId::from("projection-retry"), 1_000)
            .await
            .is_err(),
        "F2/E2 projection failure is returned",
    );
    let resident = repo
        .get(&SessionId::from("projection-retry"))
        .await
        .unwrap();
    assert!(
        matches!(
            resident.environment,
            awaken_session_contract::SessionEnvironmentState::Resident { .. }
        ),
        "F2/E2 durable Resident is the retry fact",
    );
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1, "F2/E2");
    assert_eq!(
        runtime.projection_attempts.load(Ordering::SeqCst),
        2,
        "F2/E2 target authority then failed adoption"
    );
    assert_eq!(runtime.adoption_attempts.load(Ordering::SeqCst), 1, "F2/E2");
    assert!(
        runtime
            .projection_installs
            .lock()
            .unwrap()
            .iter()
            .all(|(_, projection, _)| matches!(
                projection.environment,
                awaken_session_contract::SessionEnvironmentState::Restoring { .. }
            )),
        "F2/E2 only authority-only projection succeeded"
    );

    app.continuations
        .ensure_environment_resident(&SessionId::from("projection-retry"), 1_000)
        .await
        .expect("F3/E3 Resident projection retry");
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1, "F3/E3");
    assert_eq!(
        runtime.projection_attempts.load(Ordering::SeqCst),
        3,
        "F3/E3"
    );
    assert_eq!(runtime.adoption_attempts.load(Ordering::SeqCst), 2, "F3/E3");
    let installs = runtime.projection_installs.lock().unwrap();
    assert_eq!(
        installs.len(),
        2,
        "F3/E3 authority plus one successful handoff"
    );
    assert_eq!(installs[1].1.environment, resident.environment, "F3/E3");
    assert_eq!(
        runtime.adoptions.lock().unwrap().as_slice(),
        [(
            "agent".into(),
            "projection-retry".into(),
            "restored-binding".into(),
        )],
        "F3/E3 exact adoption succeeds once",
    );
}

#[tokio::test]
async fn external_checkpoint_retention_never_invokes_the_coordinator_runtime() {
    // Frozen-topology decision table: C1 registered cloud Worker; C2
    // checkpoint-and-release; C3 Resident idle due / Hibernated driving ingress.
    // X1 Resident without a verified capable source Worker refuses before CAS;
    // X2 C1+C2+Hibernated commits Restoring for a future compatible target.
    // Both perform zero
    // Coordinator physical effects. The exact Worker owns those effects.
    // Local effects and self-hosted refusal have separate positive/negative tests.
    let resident_repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(
        resident_repo.as_ref(),
        externally_placed(generated_session("external-resident")),
    )
    .await;
    let resident_runtime = Arc::new(ContinuationRuntime::default());
    let resident_app = application_with_runtime(
        resident_runtime.clone(),
        resident_repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    assert!(
        resident_app
            .continuations
            .reconcile_environment_continuation(&SessionId::from("external-resident"), 2_000)
            .await
            .is_err(),
        "X1 no verified source Worker, no Suspend intent"
    );
    assert!(matches!(
        resident_repo
            .get(&SessionId::from("external-resident"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Resident { .. }
    ));
    assert_eq!(resident_runtime.quiesces.load(Ordering::SeqCst), 0, "X1/E1");
    assert_eq!(
        resident_runtime.checkpoints.load(Ordering::SeqCst),
        0,
        "X1/E1"
    );

    let hibernated_repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(
        hibernated_repo.as_ref(),
        externally_placed(hibernated_session("external-hibernated", 100_000)),
    )
    .await;
    let hibernated_runtime = Arc::new(ContinuationRuntime::default());
    let hibernated_app = application_with_runtime(
        hibernated_runtime.clone(),
        hibernated_repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    let restoring = hibernated_app
        .continuations
        .ensure_environment_resident(&SessionId::from("external-hibernated"), 1_000)
        .await
        .unwrap();
    assert!(matches!(
        restoring.environment,
        awaken_session_contract::SessionEnvironmentState::Restoring { .. }
    ));
    assert!(
        restoring.needs_run_free_preparation_worker(),
        "X2 unbound target"
    );
    assert!(
        !restoring.has_unfinished_worker_realization().unwrap(),
        "X2 old source released"
    );
    assert_eq!(
        hibernated_runtime.restores.load(Ordering::SeqCst),
        0,
        "X2/E2"
    );
    assert_eq!(
        hibernated_runtime
            .projection_attempts
            .load(Ordering::SeqCst),
        0,
        "X2/E2",
    );
}

// Cause/effect design: C1=Suspending/Uploading with the exact current
// realization frozen into the operation; C8=driving message arrives. The
// message joins the committed operation: complete checkpoint+prepare+dispose,
// then E5 restore exactly once. A legacy/foreign preparation fence remains
// rejected by the adjacent continuation authority table; this fixture must not
// weaken that invariant merely because it starts directly in Uploading. No
// cancellation branch or second resume queue exists.
#[tokio::test]
async fn driving_ingress_during_upload_completes_suspend_then_restores() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut session = generated_session("during-upload");
    let realization = session.realization.clone();
    let operation = session
        .environment
        .begin_suspend_at(
            "workspace",
            &awaken_session_types::SessionId::from("during-upload"),
            0,
            realization,
            2_000,
        )
        .unwrap()
        .clone();
    let generation = session.environment.generation().unwrap().clone();
    session
        .environment
        .record_quiescence(
            &awaken_session_contract::QuiescenceReceipt {
                effect_id: operation.effect_id().to_owned(),
                generation_id: generation.id().to_owned(),
                activity_epoch: 0,
                live_environment_effects: 0,
                mcp_generations: Vec::new(),
            },
            &[],
        )
        .unwrap();
    create(repo.as_ref(), session).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    app.continuations
        .ensure_environment_resident(&SessionId::from("during-upload"), 2_000)
        .await
        .unwrap();
    assert_eq!(runtime.quiesces.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.checkpoints.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 1);
}

// Cause/effect design: C7=expired Hibernated checkpoint and C8=driving event.
// Expiry rule => delete idempotently before dropping the reference, E7 fresh
// Unmaterialized generation, and never call restore.
#[tokio::test]
async fn expired_checkpoint_is_deleted_then_rebuilt_from_frozen_environment() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), hibernated_session("expired", 100)).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    app.continuations
        .ensure_environment_resident(&SessionId::from("expired"), 1_000)
        .await
        .unwrap();
    assert_eq!(runtime.deletes.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 0);
    assert!(matches!(
        repo.get(&SessionId::from("expired"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Unmaterialized
    ));
}

// Cause/effect design: C7=expired and checkpoint deletion fails. Expiry cleanup
// rule => E3 retain Hibernated reference (no fresh generation yet); retry
// replays delete, then and only then transitions to Unmaterialized.
#[tokio::test]
async fn expired_checkpoint_delete_failure_retains_reference_for_retry() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    create(repo.as_ref(), hibernated_session("delete-retry", 100)).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    runtime.fail_delete_once.store(true, Ordering::SeqCst);
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    assert!(
        app.continuations
            .ensure_environment_resident(&SessionId::from("delete-retry"), 1_000)
            .await
            .is_err()
    );
    assert!(matches!(
        repo.get(&SessionId::from("delete-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Hibernated { .. }
    ));
    app.continuations
        .ensure_environment_resident(&SessionId::from("delete-retry"), 1_000)
        .await
        .unwrap();
    assert_eq!(runtime.deletes.load(Ordering::SeqCst), 2);
    assert!(matches!(
        repo.get(&SessionId::from("delete-retry"))
            .await
            .unwrap()
            .environment,
        awaken_session_contract::SessionEnvironmentState::Unmaterialized
    ));
}

// Cause/effect design: C1=terminal command races a Hibernated Session whose
// frozen Environment projection contains a checkpoint; C2=the Runtime terminal
// preparation and disposal effects succeed. Terminal rule R7 => E8 install the
// frozen checkpoint projection for each closed action, execute one physical
// disposal, never call ordinary restore or the application expiry-delete side
// channel, and commit terminal cleanup through the two-stage protocol.
#[tokio::test]
async fn terminal_cleanup_delegates_checkpoint_to_the_one_runtime_effect() {
    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    let mut session = hibernated_session("terminal", 100_000);
    // C3 the previous owner has expired; the local cleanup claim may take
    // ownership. A live foreign fixture would correctly defer all effects.
    session.realization.as_mut().unwrap().expires_at_unix_ms = 1;
    create(repo.as_ref(), session).await;
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );
    app.termination_commands
        .terminate_session(
            "terminal",
            "2026-08-11T00:00:00Z",
            awaken_session_contract::ManagedLifecycleFact {
                id: "terminal-archive".into(),
                object_id: "terminal".into(),
                workspace_id: Some("workspace".into()),
                event_type: "session.archived".into(),
                timestamp: 1,
                runtime_interval: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(
        runtime
            .terminal_checkpoint_projections
            .load(Ordering::SeqCst),
        2,
        "Prepare and Dispose each install their exact aggregate snapshot"
    );
    assert_eq!(runtime.terminal_cleanups.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.deletes.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.restores.load(Ordering::SeqCst), 0);
    assert!(
        repo.get(&SessionId::from("terminal"))
            .await
            .unwrap()
            .terminal_cleanup
            .is_completed()
    );
}

// The continuation orchestrates only what the Session aggregate decides. Rows
// adopted from the Environment transition table that change behaviour:
//
// | Rule | committed step | cause | effect |
// | O1 | ReadyToDispose without its checkpoint | inconsistent evidence | refused (was: silently "no work"); zero effects; root unchanged |
// | O2 | Uploading whose operation lease the root superseded | stale lease | refused before the checkpoint effect (was: effect attempted) |
// | O3 | legacy Restoring with a superseded operation lease | first target unknown | refused without inventing a creator |
// | O4 | Restoring without a current delivery lease | no grant | stays pending; zero restore effects |
// | O5 | tracked Restoring with successor delivery | write-ahead protocol known | restore; logical operation unchanged; first target grant recorded |
#[tokio::test]
async fn continuation_refuses_inconsistent_evidence_and_superseded_operation_leases() {
    let superseded = crate::session_resource::SessionRealizationLease {
        owner: "continuation-worker-a".into(),
        runtime_incarnation: "continuation-runtime-a".into(),
        epoch: 3,
        expires_at_unix_ms: u64::MAX,
    };
    let uploading = |id: &str, lease: Option<crate::session_resource::SessionRealizationLease>| {
        let mut session = generated_session(id);
        let operation = session
            .environment
            .begin_suspend_at(
                "workspace",
                &awaken_session_types::SessionId::from(id),
                0,
                lease,
                2_000,
            )
            .unwrap()
            .clone();
        let generation_id = session.environment.generation().unwrap().id().to_owned();
        session
            .environment
            .record_quiescence(
                &awaken_session_contract::QuiescenceReceipt {
                    effect_id: operation.effect_id().to_owned(),
                    generation_id,
                    activity_epoch: 0,
                    live_environment_effects: 0,
                    mcp_generations: Vec::new(),
                },
                &[],
            )
            .unwrap();
        session
    };

    // O1
    let mut inconsistent = uploading("inconsistent-evidence", None);
    let realization = inconsistent.realization.clone();
    if let awaken_session_contract::SessionEnvironmentState::Suspending {
        suspend_phase,
        operation,
        ..
    } = &mut inconsistent.environment
    {
        *suspend_phase = awaken_session_contract::SuspendPhase::ReadyToDispose;
        // O1 retains its original inconsistent persisted evidence. Importing
        // this wire grants no transition or current provider authority.
        let mut wire = serde_json::to_value(&*operation).unwrap();
        wire["realization"] = serde_json::to_value(realization).unwrap();
        *operation = serde_json::from_value(wire).unwrap();
    }
    // O2
    let stale_upload = uploading("stale-upload", Some(superseded.clone()));
    // O3
    let mut stale_restore = hibernated_session("stale-restore", 100_000);
    stale_restore
        .environment
        .begin_restore(
            "workspace",
            &awaken_session_types::SessionId::from("stale-restore"),
            1,
            Some(superseded.clone()),
            1_000,
        )
        .unwrap();
    let mut unfenced_restore = hibernated_session("unfenced-restore", 100_000);
    unfenced_restore
        .environment
        .begin_restore(
            "workspace",
            &SessionId::from("unfenced-restore"),
            1,
            Some(superseded),
            1_000,
        )
        .unwrap();
    unfenced_restore.realization = None;
    // The new root command marks prospective target admission before a
    // successor exists. Raw legacy Restoring above intentionally lacks it.
    let mut tracked = awaken_session_contract::SessionAggregate::try_from(hibernated_session(
        "tracked-restore",
        100_000,
    ))
    .unwrap();
    tracked
        .environment()
        .begin_restore("workspace", 1_000)
        .unwrap();
    let mut tracked = tracked.into_snapshot();
    let mut delivery = tracked.realization.clone().unwrap();
    delivery.epoch =
        awaken_lease_contract::fence::Epoch::successor_of_granted(Some(delivery.epoch))
            .expect("fixture successor grant")
            .get();
    delivery.owner.push_str("-next");
    delivery.runtime_incarnation.push_str("-next");
    tracked.realization = Some(delivery);

    let repo = Arc::new(
        awaken_session_store::SqliteManagedSessionRepository::open_in_memory()
            .await
            .unwrap(),
    );
    for session in [
        inconsistent.clone(),
        stale_upload.clone(),
        stale_restore.clone(),
        unfenced_restore.clone(),
        tracked.clone(),
    ] {
        create(repo.as_ref(), session).await;
    }
    let runtime = Arc::new(ContinuationRuntime::default());
    let app = application_with_runtime(
        runtime.clone(),
        repo.clone(),
        Arc::new(RecordingEnvironmentSource::default()),
    );

    for (rule, id, before) in [
        ("O1", "inconsistent-evidence", &inconsistent),
        ("O2", "stale-upload", &stale_upload),
    ] {
        assert!(
            app.continuations
                .reconcile_environment_continuation(&SessionId::from(id), 2_000)
                .await
                .is_err(),
            "{rule} refused"
        );
        assert_eq!(
            repo.get(&SessionId::from(id)).await.unwrap().environment,
            before.environment,
            "{rule} root unchanged"
        );
    }
    assert!(
        app.continuations
            .ensure_environment_resident(&SessionId::from("stale-restore"), 1_000)
            .await
            .is_err(),
        "O3 unknown legacy target creator is refused"
    );
    assert_eq!(
        repo.get(&SessionId::from("stale-restore"))
            .await
            .unwrap()
            .environment,
        stale_restore.environment,
        "O3 root unchanged"
    );
    app.continuations
        .reconcile_environment_continuation(&SessionId::from("unfenced-restore"), 2_000)
        .await
        .expect("O4 remains pending without I/O");
    assert_eq!(
        repo.get(&SessionId::from("unfenced-restore"))
            .await
            .unwrap()
            .environment,
        unfenced_restore.environment,
        "O4 root unchanged"
    );
    let restored = app
        .continuations
        .ensure_environment_resident(&SessionId::from("tracked-restore"), 1_000)
        .await
        .expect("O5 current root delivery restores");
    assert_eq!(
        restored.environment.binding(),
        Some("restored-binding"),
        "O5"
    );
    let origin = restored
        .environment_materialization()
        .unwrap()
        .origin()
        .unwrap();
    assert_eq!(
        origin.realization(),
        restored.realization.as_ref(),
        "O5 first physical grant is the local Runtime's newly admitted target"
    );
    let awaken_session_contract::SessionEnvironmentState::Restoring { operation, .. } =
        &tracked.environment
    else {
        unreachable!()
    };
    assert!(
        matches!(origin.kind(), awaken_session_contract::SessionEnvironmentEffectKind::Restore { operation: original, .. }
        if original.as_ref() == operation),
        "O5 immutable logical operation"
    );
    assert_eq!(
        runtime.checkpoints.load(Ordering::SeqCst),
        0,
        "O2 no effect"
    );
    assert_eq!(
        runtime.preparations.load(Ordering::SeqCst),
        0,
        "O1 no effect"
    );
    assert_eq!(runtime.disposals.load(Ordering::SeqCst), 0, "O1 no effect");
    assert_eq!(
        runtime.restores.load(Ordering::SeqCst),
        1,
        "O5 one restore; O3/O4 no extra effect"
    );
}

mod backend_takeover;

mod self_hosted_work;

mod worker_protocol;
