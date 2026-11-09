// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Static owner: the one definition of the neutral behaviour a runtime that does not own a
// @formal reason: SessionRuntime role exposes (the former trait defaults, written once as neutral_role!
// @formal reason: and as the NeutralRuntime value). Dynamic path: ownership queries answer nothing, reads
// @formal reason: answer empty, every write and effect is refused as unavailable before any state, store,
// @formal reason: or authorization decision, and streaming delegates to the core run; no transition,
// @formal reason: persistence, or authorization decision is taken here, so no parallel Session state
// @formal reason: authority can arise from a runtime that answers None for a role.
//! Neutral behaviour for [`SessionRuns`] roles a runtime does not own: [`neutral_role!`]
//! writes it once per role and [`NeutralRuntime`] is that behaviour as a value partial doubles forward to.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;

/// Implement one [`SessionRuns`] role for a type with the **neutral** behaviour a
/// runtime that does not own the role used to get from the trait defaults: ownership
/// queries answer nothing, reads are empty, writes are refused as unavailable, and
/// streaming delegates to `run`. Test doubles and narrow in-process runtimes use it
/// so the neutral behaviour is written once here instead of copied per fake.
#[macro_export]
macro_rules! neutral_role {
    (RealizationRuntime for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::RealizationRuntime for $ty {
            async fn bind_run_free_realization_driver(
                &self,
                permit: $crate::SessionRealizationPermit,
            ) -> Result<$crate::SessionRealizationPermit, ::awaken_runtime_contract::runs::RunError> {
                Ok(permit)
            }

            /// Sample the execution host's elapsed clock before a Control request.
            /// A Runtime without this port cannot claim local timed execution proof.
            fn observe_realization_request(
                &self,
            ) -> Result<
                awaken_lease_contract::authority::AuthorityProofStarted,
                ::awaken_runtime_contract::runs::RunError,
            > {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not provide an execution authority clock",
                ))
            }

            /// Reconcile the existing Runtime projections through the given Control
            /// owner. Local and Worker deployment use one slot-based selection and
            /// physical-cutoff refresh algorithm; no durable Session rescan is implied.
            async fn renew_session_realization_projections(
                &self,
                _control: &dyn $crate::SessionRealizationControl,
                _owner: &str,
                _runtime_incarnation: &str,
                _timing: awaken_lease_contract::authority::AuthorityLeaseTiming,
            ) -> Result<usize, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not reconcile realization time proofs",
                ))
            }

            /// Install one complete Control-frozen Session projection. Dispatch and
            /// realization are explicit modes of this single port; callers must never
            /// lower publication, baseline, request context, Environment, or lease
            /// fields independently.
            async fn install_session_projection(
                &self,
                _thread: &str,
                _projection: $crate::FrozenSessionProjection,
                _mode: $crate::SessionProjectionInstallMode,
            ) -> Result<(), $crate::SessionRealizationEffectFailure> {
                Err((::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement complete Session projection installation",
                )).into())
            }

            /// Install a monotonic same-owner/same-incarnation/same-epoch successor of
            /// an already-installed realization fence. This is the only lease-only
            /// Runtime mutation; it deliberately carries no projection or phase action.
            async fn renew_session_realization_lease(
                &self,
                _thread: &str,
                _lease: $crate::ObservedSessionRealizationLease,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement Session realization lease renewal",
                ))
            }

            /// Forget one failed realization fence from disposable Runtime state. The
            /// aggregate remains the sole lease authority: this hook only prevents a
            /// later retry from authorizing effects with a lease that Control has
            /// already failed or may have failed before losing its response.
            async fn invalidate_session_realization_lease(
                &self,
                _thread: &str,
                _lease: &::awaken_session_configuration_contract::resource::SessionRealizationLease,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Ok(())
            }


        }
    };
    (RealizationEffects for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::RealizationEffects for $ty {
            /// Validate the exact provider-effective Sandbox layout without publishing
            /// process-local state or performing provider, cache, Skill, File, Vault,
            /// Repository, or Git I/O. Session creation and Resource mutation call this
            /// before their durable/effect boundaries; Runtime repeats it at the final
            /// realization edge as defense in depth.
            fn validate_session_sandbox_layout(
                &self,
                _thread: &str,
                layout: &::awaken_session_configuration_contract::SessionSandboxLayout,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                if layout.resources.iter().any(|binding| {
                    matches!(
                        binding.target,
                        awaken_resource_contract::InputResourceId::Repository(_)
                    )
                }) {
                    return Err(::awaken_runtime_contract::runs::RunError::unavailable(
                        "runtime does not implement Repository Sandbox-layout validation",
                    ));
                }
                Ok(())
            }

            /// Persist one verified filesystem checkpoint. Replays with the same
            /// operation id must return the same authoritative object receipt.
            async fn checkpoint_session_environment(
                &self,
                _thread: &str,
                _request: ::awaken_session_contract::SandboxCheckpointRequest,
            ) -> Result<::awaken_session_contract::CheckpointReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_environment_checkpoint_unsupported",
                    "Runtime does not implement Session environment checkpointing",
                ))
            }

            /// Complete every live source-durability effect without deleting the
            /// source. The aggregate must durably admit the returned receipt before it
            /// invokes physical disposal.
            async fn prepare_checkpoint_source_disposal(
                &self,
                _thread: &str,
                _preparation: &::awaken_session_contract::SourceReleasePreparationEffect,
                _generation: &::awaken_session_contract::SandboxGeneration,
                _source_binding: &str,
            ) -> Result<::awaken_session_contract::SourceReleasePreparedReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_environment_checkpoint_unsupported",
                    "Runtime does not implement checkpoint source release preparation",
                ))
            }

            /// Physically dispose the source only after the aggregate has durably
            /// committed the exact source-release preparation receipt.
            async fn dispose_prepared_checkpoint_source(
                &self,
                _thread: &str,
                _disposal: &::awaken_session_contract::SourceReleaseDisposal,
            ) -> Result<::awaken_session_contract::SourceDisposedReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_environment_checkpoint_unsupported",
                    "Runtime does not implement prepared checkpoint source disposal",
                ))
            }

            /// Restore a distinct environment from the exact durable checkpoint.
            async fn restore_checkpointed_session_environment(
                &self,
                _request: ::awaken_provisioning_contract::SandboxRestoreRequest,
                _realization: &::awaken_session_configuration_contract::resource::SessionRealizationLease,
            ) -> Result<::awaken_session_contract::RestoreReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_environment_checkpoint_unsupported",
                    "Runtime does not implement Session environment restore",
                ))
            }

            /// Idempotently delete checkpoint bytes at a terminal edge. It never
            /// restores the Environment merely to clean it up.
            async fn delete_session_checkpoint(
                &self,
                _thread: &str,
                _checkpoint: &::awaken_provisioning_contract::SandboxCheckpointRef,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_environment_checkpoint_unsupported",
                    "Runtime does not implement Session environment checkpoint deletion",
                ))
            }

            /// Apply one complete, aggregate-authored Resource transition. Live
            /// add/update/delete, rollback, and restart restoration converge here;
            /// Runtime never guesses the prior generation from a process-local cache or
            /// re-resolves Agent defaults/current Resource configuration.
            async fn apply_session_inputs(
                &self,
                _thread: &str,
                _transition: &::awaken_session_configuration_contract::resource::SessionResourceTransition,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Ok(())
            }

            /// Execute terminal Repository publication under the same realization
            /// generation that owns the cleanup command set and return either its
            /// secret-free receipt or one permanent compare-and-swap rejection. The
            /// caller verifies and durably records that outcome before ordinary root
            /// cleanup may dispose the shared environment. Runtimes must override this
            /// edge and carry the lease to the Repository transport boundary; falling
            /// back would erase the terminal ownership proof.
            async fn execute_terminal_repository_publication_for_lease(
                &self,
                _command: ::awaken_session_contract::SessionRepositoryPublicationCommand,
                _lease: &::awaken_session_configuration_contract::resource::SessionRealizationLease,
            ) -> Result<::awaken_session_contract::SessionRepositoryPublicationEffect, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_repository_publication_effect_runtime_unsupported",
                    "runtime does not implement realization-fenced terminal Repository publication",
                ))
            }

            /// Execute the one aggregate-wide physical disposal after every
            /// preparation is durable. The typed effect carries the exact prepared
            /// predecessor plus the current live successor lease.
            async fn dispose_terminal_cleanup_for_effect(
                &self,
                _effect: ::awaken_session_contract::SessionTerminalCleanupDisposalEffect,
            ) -> Result<::awaken_session_contract::SessionCleanupDisposalReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_terminal_cleanup_disposal_runtime_unsupported",
                    "runtime does not implement realization-fenced Session cleanup disposal",
                ))
            }
        }
    };
    (ChildRunCoordination for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::ChildRunCoordination for $ty {
            /// Persist one complete self-affine Session Run as an unclaimable reservation.
            /// Implementations must use their existing durable Run dispatch authority;
            /// the default fails closed rather than executing inline.
            async fn reserve_session_run(
                &self,
                _command: $crate::AdmitSessionRun,
            ) -> Result<$crate::SessionRunReservation, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement durable Session Run reservations",
                ))
            }

            async fn run_prepared_session_run(
                &self,
                _command: $crate::AdmitPreparedSessionRun,
                _activity: &dyn $crate::SessionRunActivityAdmitter,
            ) -> Result<::awaken_agent_contract::agent::run::RunState, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement prepared Session Run admission",
                ))
            }

            /// Publish one exact reservation only after the Session root committed its
            /// activity epoch. Ordinary Worker claim/execution remains the sole runner.
            async fn activate_session_run(
                &self,
                _delivery: $crate::SessionRunDelivery,
            ) -> Result<$crate::SessionRunActivation, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement durable Session Run activation",
                ))
            }

            /// Register a foreground observer before publishing a delivery, then wait
            /// for the exact committed Run to become `Awaiting` or `Ended`.
            ///
            /// The admission plan is produced only after the Session application has
            /// committed its exact activity receipt. Recovery-only plans still wait on
            /// committed Thread truth and never create another reservation/activity.
            /// Public queued Event acceptance has its own durable command boundary and
            /// does not wait through this foreground observation port.
            async fn activate_and_observe_session_run(
                &self,
                _admission: $crate::AdmittedSessionRun,
                _input_message_ids: Vec<String>,
                _sink: Option<Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
            ) -> Result<::awaken_runtime_contract::runs::StepOutcome, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement durable Session Run observation",
                ))
            }





            /// Admit one ordinary child Run after the Session application has validated
            /// the frozen roster and lifecycle. Implementations must use their canonical
            /// durable Run ingress; the default fails closed rather than spawning a
            /// process-local task.
            async fn admit_coordinated_run(
                &self,
                _command: $crate::CoordinatedRunCommand,
            ) -> Result<$crate::SessionAgentMessageReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "asynchronous Agent coordination is unsupported",
                ))
            }



            /// Subscribe to neutral live observations for one already-admitted root or
            /// child logical Thread. `None` is the fail-closed default: committed events
            /// remain available, but no Runtime without an exact Thread-scoped observer
            /// can accidentally leak previews across Threads. This port is a view over
            /// the Runtime's existing live hub, not another fan-out or replay owner.
            async fn subscribe_session_thread_live(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _thread_id: &str,
            ) -> Result<Option<Box<dyn $crate::SessionThreadLiveSubscription>>, ::awaken_runtime_contract::runs::RunError>
            {
                Ok(None)
            }

            /// Admit one Session-approved child report as immutable input of the
            /// deterministic primary Run. Implementations must not stage a parallel
            /// Outbox/Inbox message for this internal Agent-to-Agent transfer.
            async fn continue_session_agent_report(
                &self,
                _command: $crate::SessionAgentReportContinuation,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "asynchronous Agent report continuation is unsupported",
                ))
            }

            /// Interrupt one logical child through its parent Session's physical commit
            /// and dispatch partition. Implementations must not open child-named storage.
            async fn interrupt_session_thread(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _child_thread_id: &awaken_agent_contract::agent::thread::Id,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "coordinated Session Thread interruption is unsupported",
                ))
            }



            /// Reply to the exact pending tool of a Primary or logical child Thread
            /// through the Session-affine claim-fenced resume/commit boundary.
            async fn reply_session_thread_tool(
                &self,
                _delivery: ::awaken_session_contract::SessionThreadToolReplyDelivery,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "Session Thread tool replies are unsupported",
                ))
            }

            /// Foreground form of [`Self::reply_session_thread_tool`]. The durable
            /// reply ingress remains identical; implementations additionally register
            /// before publication and project the next committed Step from Thread
            /// truth. No inline executor is authorized by this observation policy.
            async fn reply_and_observe_session_thread_tool(
                &self,
                _delivery: ::awaken_session_contract::SessionThreadToolReplyDelivery,
        _stream_sink: Option<std::sync::Arc<dyn awaken_agent_contract::stream::sink::Sink>>,
            ) -> Result<::awaken_runtime_contract::runs::StepOutcome, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "Session Thread tool reply observation is unsupported",
                ))
            }

            /// Commit the absorbing archive disposition on one logical child Thread
            /// through its parent Session partition. Implementations must not mutate a
            /// protocol cache or open child-named storage.
            async fn archive_session_thread(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _thread_id: &str,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "durable coordinated Thread archive is unsupported",
                ))
            }

            /// Stop the parent Run, wait until it can no longer commit a delegation, and
            /// then read the complete child set from durable runtime authority.
            async fn quiesce_terminal_delegations(
                &self,
                thread: &str,
            ) -> Result<::awaken_session_application_contract::DelegatedRunSnapshot, ::awaken_runtime_contract::runs::RunError> {
                $crate::StreamingRuns::interrupt(self, thread).await?;
                Ok(::awaken_session_application_contract::DelegatedRunSnapshot {
                    delegated_runs: $crate::SessionCoordinationReads::delegated_runs(self, thread)
                        .await?,
                    coordinated_thread_ids: Vec::new(),
                    watermark: 0,
                    runtime_commit_cursor:
                        $crate::ThreadReads::session_thread_recovery_snapshot(
                            self,
                            &::awaken_session_types::SessionId::from(thread),
                            thread,
                        )
                        .await?
                        .map(|snapshot| snapshot.store_cursor)
                        .unwrap_or_default(),
                })
            }


        }

    };
    (SessionCoordinationReads for $ty:ty) => {
        #[::async_trait::async_trait]
impl $crate::SessionCoordinationReads for $ty {
            async fn source_dispatch_observation(
                &self,
                _session: &awaken_session_contract::PersistedSession,
            ) -> $crate::SessionSourceDispatchObservation {
                Default::default()
            }

            async fn session_run_command_receipt(
                &self,
                _command: &$crate::AdmitSessionRun,
            ) -> Result<Option<$crate::SessionRunReservation>, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "exact Session Run command receipt is unavailable",
                ))
            }

            async fn task_callback_source(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _thread_id: &::awaken_agent_contract::ThreadId,
                _root_agent_id: &str,
            ) -> Result<
                Option<(
                    String,
                    ::awaken_agent_contract::agent::delegation::DelegationOrigin,
                )>,
                ::awaken_runtime_contract::runs::RunError,
            > {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "Task callback membership is unavailable",
                ))
            }

            async fn task_origin_execution(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _thread_id: &::awaken_agent_contract::ThreadId,
                _origin_run_id: &::awaken_agent_contract::RunId,
            ) -> Result<
                Box<(
                    ::awaken_runtime_contract::RunActivation,
                    Vec<::awaken_runtime_contract::ExecutableAgentSnapshot>,
                )>,
                ::awaken_runtime_contract::runs::RunError,
            > {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "original Task execution source is unavailable",
                ))
            }

            async fn coordinated_admission_receipt(
                &self,
                _command: $crate::CoordinatedAdmissionRef<'_>,
            ) -> Result<Option<$crate::SessionAgentMessageReceipt>, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "original coordinated admission recovery is unsupported",
                ))
            }

            /// Read the exact Run lifecycle from existing committed Thread truth. This
            /// is the recovery observation for batch advancement, not a completion
            /// registry or protocol event cache.
            async fn session_run_state(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _run_id: &awaken_agent_contract::agent::run::Id,
            ) -> Result<Option<awaken_agent_contract::agent::run::RunState>, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement Session Run recovery",
                ))
            }

            /// Read the runtime-owned, durable child-Run relationships for `thread`.
            /// Protocol adapters use this only to rebuild disposable projections after a
            /// restart; the runtime relationship registry remains the sole authority.
            async fn delegated_runs(
                &self,
                _thread: &str,
            ) -> Result<Vec<::awaken_runtime_contract::runs::DelegatedRun>, ::awaken_runtime_contract::runs::RunError> {
                Ok(Vec::new())
            }

            /// Rebuild the Session's coordinated child-Thread links from existing
            /// committed ToolBatch/transcript/dispatch facts. This is a query, not a
            /// relationship repository.
            /// `observed_root` may borrow an atomic prefix already read for this Session
            /// during a larger read-only projection. Implementations must reject a
            /// different root identity and fence enrichment to that prefix. `None`
            /// reads the current prefix; command admission and final validation use it.
            async fn coordinated_threads(
                &self,
                session_id: &::awaken_session_types::SessionId,
                observed_root: Option<
                    &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
                >,
            ) -> Result<Vec<$crate::CoordinatedThreadLink>, ::awaken_runtime_contract::runs::RunError> {
                if observed_root.is_some_and(|snapshot| snapshot.thread_id.0 != session_id.as_str())
                {
                    return Err(::awaken_runtime_contract::runs::RunError::internal(
                        "coordination query received a snapshot for a different Session root",
                    ));
                }
                Ok(Vec::new())
            }

            /// Read and validate the exact committed Awaiting coordinate that a Primary
            /// or child Thread tool reply intends to answer. The command already carries
            /// its admission-time Run/correlation identity; this returns only the current
            /// dispatch activity coordinate. Implementations revalidate the command when
            /// applying the reply so a concurrent resume or later Run fails closed.
            async fn session_thread_tool_reply_fence(
                &self,
                _command: &::awaken_session_contract::SessionThreadToolReplyCommand,
            ) -> Result<::awaken_session_contract::SessionThreadToolReplyFence, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "Session Thread tool reply fencing is unsupported",
                ))
            }

            /// Validate one model-facing Agent command against the source Run's exact
            /// committed `ActiveToolBatch`. Implementations must use the same atomic
            /// Thread recovery prefix as ordinary crash recovery; a process-local tool
            /// context or authenticated Worker claim alone is not sufficient proof of
            /// call identity or payload. Success returns the command reconstructed from
            /// that committed prefix; Session policy consumes that value instead of
            /// trusting a second copy supplied by the caller. The fail-closed default
            /// keeps lightweight runtimes from silently becoming a second trusted
            /// command source.
            async fn validate_session_agent_message_source(
                &self,
                _command: &$crate::SessionAgentMessageCommand,
            ) -> Result<$crate::SessionAgentMessageCommand, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "durable Agent message source validation is unsupported",
                ))
            }
}
    };
    (BudgetAccounting for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::BudgetAccounting for $ty {
            /// Resume an exact `BudgetReached` ticket without injecting transcript
            /// content. Implementations reuse the foreground Run driver or the existing
            /// durable dispatch row; they must not enqueue a replacement Run.
            async fn resume_budget_reached(
                &self,
                _delivery: ::awaken_session_application_contract::SessionBudgetResumeDelivery,
            ) -> Result<::awaken_session_application_contract::SessionBudgetResumeDisposition, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "budget-paused Run resumption is unsupported",
                ))
            }

            /// Discover current budget-paused continuations from committed Run tickets
            /// and existing Session-affine dispatch rows. This is a recovery query over
            /// those authorities, never a pause registry.
            async fn session_budget_resume_tickets(
                &self,
                _session_id: &::awaken_session_types::SessionId,
            ) -> Result<Vec<::awaken_session_application_contract::SessionBudgetResumeTicket>, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "budget-paused Run discovery is unsupported",
                ))
            }

            /// The Session's accumulated token usage across all Runs, surfaced on the
            /// session's `usage` field. The default is empty — a runtime that reports no usage
            /// (the deterministic in-process models).
            async fn session_usage(
                &self,
                _thread: &str,
            ) -> Result<::awaken_session_contract::SessionUsage, ::awaken_runtime_contract::runs::RunError> {
                Ok(::awaken_session_contract::SessionUsage::default())
            }

            /// Read usage for one logical Thread from its parent Session partition.
            /// Global stores may use `thread_id` directly; filesystem/SQLite adapters
            /// must retain `session_id` as the physical read owner.
            async fn session_thread_usage(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                thread_id: &str,
            ) -> Result<::awaken_session_contract::SessionUsage, ::awaken_runtime_contract::runs::RunError> {
                $crate::BudgetAccounting::session_usage(self, thread_id).await
            }
        }
    };
    (StreamingRuns for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::StreamingRuns for $ty {
            async fn cancel_session_run(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _run_id: &::awaken_agent_contract::agent::run::Id,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "exact Session Run cancellation is unavailable",
                ))
            }

            /// Run one request with its protocol-projected, backend-neutral content
            /// owner. Adapters that do not support attributed capture may use the
            /// compatibility default; runtime hosts override it and persist attribution
            /// on the durable activation.
            async fn run_attributed(
                &self,
                agent: &str,
                thread: &str,
                content: Vec<
                    ::awaken_agent_contract::agent::content::ContentBlock,
                >,
                _data_subject_id: Option<String>,
            ) -> Result<::awaken_runtime_contract::runs::StepOutcome, ::awaken_runtime_contract::runs::RunError> {
                $crate::SessionRuns::run(self, agent, thread, content).await
            }

            /// Run one user request, installing `sink` as the Run's best-effort live-progress
            /// channel so the adapter can project in-flight `stream::Kind` into
            /// `event_start`/`event_delta` previews. The committed [`::awaken_runtime_contract::runs::StepOutcome`] is
            /// identical to [`run`](Self::run) — the sink only mirrors in-flight events. The
            /// default ignores the sink and delegates to `run`, so a host without a
            /// streaming path (or a test double) is unaffected.
            async fn run_streaming(
                &self,
                agent: &str,
                thread: &str,
                content: Vec<
                    ::awaken_agent_contract::agent::content::ContentBlock,
                >,
                _sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
            ) -> Result<::awaken_runtime_contract::runs::StepOutcome, ::awaken_runtime_contract::runs::RunError> {
                $crate::SessionRuns::run(self, agent, thread, content).await
            }

            /// Streaming counterpart of [`run_attributed`](Self::run_attributed).
            async fn run_streaming_attributed(
                &self,
                agent: &str,
                thread: &str,
                content: Vec<
                    ::awaken_agent_contract::agent::content::ContentBlock,
                >,
                _data_subject_id: Option<String>,
                sink: Arc<dyn awaken_agent_contract::stream::sink::Sink>,
            ) -> Result<::awaken_runtime_contract::runs::StepOutcome, ::awaken_runtime_contract::runs::RunError> {
                $crate::StreamingRuns::run_streaming(self, agent, thread, content, sink).await
            }

            /// Interrupt the run in flight on `thread` (a `user.interrupt`): cancel it so
            /// an in-progress outcome ends `interrupted`. A no-op when nothing is running.
            async fn interrupt(&self, _thread: &str) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Ok(())
            }

            /// Rebind `thread` to `model` for its subsequent Runs (R5, per-Run override).
            /// The default is a no-op, so a host without per-thread model routing is
            /// unaffected; the server impl re-stages the thread's model and evicts the
            /// cached context so the next Run resolves the new executor.
            async fn rebind_model(
                &self,
                _thread: &str,
                _model: &str,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Ok(())
            }

            /// Whether the thread's selected model accepts a system message after the
            /// conversation has started. Runtimes whose models do not support this can
            /// fail admission before the Managed adapter persists the inbound event.
            async fn supports_mid_conversation_system(
                &self,
                _thread: &str,
            ) -> Result<bool, ::awaken_runtime_contract::runs::RunError> {
                Ok(true)
            }

            /// The tool currently blocking `thread`, if any. Admission uses this
            /// read-only projection to reject events that cannot legally precede the
            /// matching result; resume remains the sole mutating authority.
            async fn pending_tool(
                &self,
                _thread: &str,
            ) -> Result<Option<::awaken_runtime_contract::runs::Pending>, ::awaken_runtime_contract::runs::RunError> {
                Ok(None)
            }
        }
    };
    (EnvironmentRuntime for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::EnvironmentRuntime for $ty {
            /// Replace the complete Session-local tool configuration after an
            /// idle-session update.
            /// Implementations rebuild the disposable runtime context; durable desired
            /// state has already committed before this projection call.
            async fn replace_session_tools(
                &self,
                _thread: &str,
                _tools: ::awaken_session_configuration_contract::SessionToolConfiguration,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::internal(
                    "session tool runtime is unsupported",
                ))
            }

            /// Adopt a previously persisted environment before reopening a Session.
            /// Implementations must validate that the binding belongs to `thread` and
            /// fail closed when it is malformed, unavailable, or owned elsewhere.
            async fn adopt_session_environment(
                &self,
                _agent: &str,
                _thread: &str,
                _binding: &str,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Ok(())
            }

            /// Close Runtime admission and prove that no primary, delegated,
            /// shared-background, MCP, tool, Hand, or child-process effect can mutate
            /// this exact environment generation.
            async fn quiesce_session_environment(
                &self,
                _thread: &str,
                _operation: &::awaken_session_contract::SessionEnvironmentOperation,
                _source_effect_id: &str,
                _source_binding: &str,
                _generation: &::awaken_session_contract::SandboxGeneration,
                _expected_mcp_generations: &[::awaken_session_configuration_contract::mcp::McpGenerationRef],
            ) -> Result<::awaken_session_contract::QuiescenceReceipt, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_environment_checkpoint_unsupported",
                    "Runtime does not implement Session environment quiescence",
                ))
            }

            /// Resolve the current versions of already-authorized Skill resource ids once
            /// at Session creation. The implementation receives only a trusted Workspace
            /// and resource ids; it performs no principal/role/policy decision.
            async fn resolve_session_skills(
                &self,
                _workspace_id: &str,
                _skills: &[awaken_agent_contract::AgentSkillBinding],
            ) -> Result<Vec<::awaken_session_configuration_contract::resource::ResolvedSkillBinding>, ::awaken_runtime_contract::runs::RunError> {
                Ok(Vec::new())
            }

        }
    };
    (ThreadReads for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::ThreadReads for $ty {
            async fn transcript_page(
                &self,
                _session: &::awaken_session_types::SessionId,
                _request: &::awaken_agent_contract::thread::read::transcript::TranscriptPageRequest,
            ) -> Result<::awaken_agent_contract::thread::read::transcript::TranscriptPage, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable("transcript pagination is unsupported"))
            }

            /// True when durable truth already exists for `thread`. Session-id minting
            /// consults this to skip ids a previous process persisted; implementations
            /// MUST answer without materializing any per-thread state (no context
            /// build, no cache entry) — probing must be free of side effects. The
            /// default reports nothing, so an ephemeral host mints densely from 0.
            async fn owns_thread(&self, _thread: &str) -> Result<bool, ::awaken_runtime_contract::runs::RunError> {
                Ok(false)
            }

            /// The committed transcript for `thread`, in commit order. Used to rehydrate a
            /// session whose in-memory record was lost (e.g. after a process restart) from
            /// durable truth: a non-empty result means the thread exists in the store. The
            /// default reports nothing, so an ephemeral host never rehydrates.
            async fn committed_messages(
                &self,
                _thread: &str,
            ) -> Result<
                Vec<::awaken_agent_contract::agent::message::Message>,
                ::awaken_runtime_contract::runs::RunError,
            > {
                Ok(Vec::new())
            }

            /// Read one internally consistent logical Thread prefix through the parent
            /// Session's physical commit partition. The primary Thread is addressed by
            /// `session_id == thread_id`; coordinated children use their own logical
            /// Thread id. Implementations must reuse
            /// the Runtime's authoritative [`RunRecoverySource`](awaken_agent_contract::thread::read::recovery::RunRecoverySource)
            /// rather than assembling messages, state, and tickets from separate reads.
            /// `None` means the logical Thread has no committed Run.
            async fn session_thread_recovery_snapshot(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _thread_id: &str,
            ) -> Result<
                Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
                ::awaken_runtime_contract::runs::RunError,
            > {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "consistent coordinated Thread recovery is unsupported",
                ))
            }

            // R0 None preserves the original fixture behavior. R1 Some refuses
            // before any recorded-prefix read; this fake owns no transaction resource.
            async fn session_thread_run_recovery_snapshot(
                &self,
                session_id: &::awaken_session_types::SessionId,
                thread_id: &str,
                run_id: &::awaken_agent_contract::agent::run::Id,
                resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
            ) -> Result<
                Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
                ::awaken_runtime_contract::runs::RunError,
            > {
                if resource.is_some() {
                    return Err(::awaken_runtime_contract::runs::RunError::unavailable(
                        "this fixture does not support retained recovery resources",
                    ));
                }
                let snapshot =
                    $crate::ThreadReads::session_thread_recovery_snapshot(
                        self, session_id, thread_id,
                    )
                    .await?;
                $crate::select_recovery_snapshot_run(snapshot, run_id)
            }

            async fn session_model_request_usage(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _current: &::awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
                _resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
            ) -> Result<Vec<::awaken_session_contract::SessionUsage>, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "model-request usage observations are unsupported by this runtime",
                ))
            }

            /// Read the durable disposition of one logical child Thread through its
            /// parent Session's physical commit partition. Legacy Threads without the
            /// state cell remain Active.
            async fn session_thread_disposition(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _thread_id: &str,
            ) -> Result<awaken_agent_contract::ThreadDisposition, ::awaken_runtime_contract::runs::RunError> {
                Ok(awaken_agent_contract::ThreadDisposition::Active)
            }

            /// Read one exact terminal Outcome projection from committed Thread truth.
            /// `None` means the id is absent or still active. Implementations must not
            /// resume the Outcome or reconstruct a terminal from an in-process
            /// [`::awaken_runtime_contract::runs::StepOutcome`].
            async fn committed_outcome_projection(
                &self,
                _thread: &str,
                _outcome_id: &str,
            ) -> Result<Option<$crate::CommittedOutcomeProjection>, ::awaken_runtime_contract::runs::RunError> {
                Ok(None)
            }
        }
    };
    (TerminalCleanup for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::TerminalCleanup for $ty {
            /// Make every source-dependent effect durable under the exact aggregate
            /// preparation fence without deleting the physical realization.
            async fn prepare_terminal_cleanup_for_effect(
                &self,
                _effect: ::awaken_session_contract::SessionTerminalCleanupEffect,
                _authorization: $crate::SessionTerminalCleanupPreparationAuthorization,
            ) -> Result<::awaken_session_contract::SessionCleanupPreparation, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_terminal_cleanup_preparation_runtime_unsupported",
                    "runtime does not implement realization-fenced Session cleanup preparation",
                ))
            }

            /// Retire only a prepared child projection after Control durably accepts
            /// its exact preparation. The shared root Environment must remain until the
            /// aggregate-wide physical disposal is complete.
            async fn acknowledge_terminal_cleanup_preparation(
                &self,
                _effect: &::awaken_session_contract::SessionTerminalCleanupEffect,
            ) {
            }

            /// Retire only the process-local teardown projection after Control has
            /// durably accepted the exact disposal receipt. No provider or Resource
            /// effect is permitted at this edge.
            async fn acknowledge_terminal_cleanup_disposal(
                &self,
                _effect: &::awaken_session_contract::SessionTerminalCleanupDisposalEffect,
            ) {
            }

            /// Retire a process-local terminal projection after Control reports that
            /// the aggregate has no remaining cleanup work. This closes final receipt
            /// response loss without replaying provider I/O or inventing another
            /// completion registry.
            async fn acknowledge_completed_terminal_cleanup(
                &self,
                _session_id: &::awaken_session_types::SessionId,
                _lease: &::awaken_session_configuration_contract::resource::SessionRealizationLease,
            ) {
            }

            /// Install the frozen facts carried by one terminal assignment without
            /// realizing Resources, adopting an Environment, or writing an ordinary
            /// Environment receipt. Cleanup effects remain gated by the exact action
            /// and lease passed to the preparation/disposal ports above.
            async fn install_terminal_cleanup_assignment(
                &self,
                _assignment: &$crate::SessionTerminalCleanupAssignment,
                _proof: $crate::ObservedSessionRealizationLease,
            ) -> Result<(), ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable_classified(
                    "session_terminal_projection_runtime_unsupported",
                    "runtime does not implement frozen terminal Session projection installation",
                ))
            }
        }
    };
    (Outcomes for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::Outcomes for $ty {
            /// Persist one Outcome aggregate without executing a Worker or Grader Run.
            /// The opaque id is supplied by the application command so crash replay and
            /// activity admission share one stable operation identity.
            async fn prepare_outcome(
                &self,
                _thread: &str,
                _outcome_id: &str,
                _description: &str,
                _rubric: &str,
                _max_iterations: u32,
            ) -> Result<u64, ::awaken_runtime_contract::runs::RunError> {
                Err(::awaken_runtime_contract::runs::RunError::unavailable(
                    "runtime does not implement durable Outcome preparation",
                ))
            }

            /// Convenience composition over the canonical prepare/continue phases.
            async fn define_outcome(
                &self,
                thread: &str,
                description: &str,
                rubric: &str,
                max_iterations: u32,
                admission: &dyn $crate::PreparedSessionRunAdmission,
            ) -> Result<$crate::OutcomeDrive, ::awaken_runtime_contract::runs::RunError> {
                let outcome_id = ::awaken_session_contract::session_outcome_convenience_id(
                    thread,
                    description,
                    rubric,
                    max_iterations,
                );
                let _ = $crate::Outcomes::prepare_outcome(
                    self,
                    thread,
                    &outcome_id,
                    description,
                    rubric,
                    max_iterations,
                )
                .await?;
                $crate::Outcomes::continue_outcome(self, thread, admission)
                    .await?
                    .ok_or_else(|| ::awaken_runtime_contract::runs::RunError::internal("prepared Outcome is not active"))
            }

            /// Continue the active Outcome after the ordinary Run resume has committed.
            /// The admission role is borrowed for this drive only. `None` is no
            /// progress; committed Thread Outcome state remains authoritative.
            async fn continue_outcome(
                &self,
                _thread: &str,
                _admission: &dyn $crate::PreparedSessionRunAdmission,
            ) -> Result<Option<$crate::OutcomeDrive>, ::awaken_runtime_contract::runs::RunError> {
                Ok(None)
            }
        }
    };
    (LiveInboxAccess for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::LiveInboxAccess for $ty {
            /// The live-inbox queue on `thread`'s in-flight Run. The default reports
            /// an inactive queue, so a host without live-inbox wiring is unaffected.
            async fn live_inbox_snapshot(
                &self,
                _thread: &str,
            ) -> Result<::awaken_session_application_contract::LiveInboxSnapshot, ::awaken_session_application_contract::LiveInboxError> {
                Ok(::awaken_session_application_contract::LiveInboxSnapshot::inactive())
            }

            /// Queue a message onto `thread`'s in-flight Run; it is folded into the
            /// running transcript at the next safe boundary. Fails `Inactive` when no
            /// native Run is executing (the caller should send a normal event instead).
            async fn live_inbox_queue(
                &self,
                _thread: &str,
                _content: Vec<
                    ::awaken_agent_contract::agent::content::ContentBlock,
                >,
            ) -> Result<u64, ::awaken_session_application_contract::LiveInboxError> {
                Err(::awaken_session_application_contract::LiveInboxError::Inactive)
            }

            /// Delete one queued (not yet consumed) message.
            async fn live_inbox_remove(
                &self,
                _thread: &str,
                _id: u64,
            ) -> Result<(), ::awaken_session_application_contract::LiveInboxError> {
                Err(::awaken_session_application_contract::LiveInboxError::Inactive)
            }

            /// Replace one queued message's content, keeping its id and position.
            async fn live_inbox_replace(
                &self,
                _thread: &str,
                _id: u64,
                _content: Vec<
                    ::awaken_agent_contract::agent::content::ContentBlock,
                >,
            ) -> Result<(), ::awaken_session_application_contract::LiveInboxError> {
                Err(::awaken_session_application_contract::LiveInboxError::Inactive)
            }

            /// Reorder the queue to exactly `order` (a full permutation of current ids).
            async fn live_inbox_reorder(
                &self,
                _thread: &str,
                _order: Vec<u64>,
            ) -> Result<(), ::awaken_session_application_contract::LiveInboxError> {
                Err(::awaken_session_application_contract::LiveInboxError::Inactive)
            }
        }
    };
    (CapabilityRuntime for $ty:ty) => {
        #[::async_trait::async_trait]
        impl $crate::CapabilityRuntime for $ty {
            /// The advertised capability surface echoed in the session's agent object. The
            /// default reports nothing; a real host overrides it with its built-in tools,
            /// custom tools, skills, and delegate roster so the session enumerates what it does.
            fn capabilities(
                &self,
            ) -> Result<::awaken_session_configuration_contract::AgentCapabilities, ::awaken_runtime_contract::runs::RunError>
            {
                Ok(::awaken_session_configuration_contract::AgentCapabilities::default())
            }

            /// The capability surface visible to one prepared session. Runtimes whose
            /// catalogs are workspace-scoped override this; simple runtimes inherit the
            /// process-wide view for backwards compatibility.
            fn capabilities_for(
                &self,
                _thread: &str,
            ) -> Result<
                ::awaken_session_configuration_contract::AgentCapabilities,
                ::awaken_runtime_contract::runs::RunError,
            > {
                $crate::CapabilityRuntime::capabilities(self)
            }

            /// The unpublished Agent's publication over this runtime's
            /// advertised surface, which is empty.
            fn unpublished_agent_publication(
                &self,
                agent_id: &str,
                model_ref: &str,
                delegate_ids: &[String],
            ) -> Result<
                ::awaken_runtime_contract::ExecutableAgentSnapshot,
                ::awaken_runtime_contract::runs::RunError,
            > {
                $crate::unpublished_agent_publication(agent_id, model_ref, Vec::new(), delegate_ids)
            }
        }
    };
}

/// The neutral role behaviour as a value: every [`SessionRuns`] role with the
/// behaviour a runtime that does not own that role used to get from the former
/// trait defaults. Partial test doubles forward the methods they do not script
/// to it, so that behaviour is defined once and read in one place.
#[derive(Clone, Copy, Debug, Default)]
pub struct NeutralRuntime;

mod mcp;

#[async_trait]
impl SessionRuns for NeutralRuntime {
    async fn run(
        &self,
        _agent: &str,
        _thread: &str,
        _content: Vec<ContentBlock>,
    ) -> Result<StepOutcome, RunError> {
        Err(RunError::unavailable(
            "the neutral runtime executes nothing",
        ))
    }
    async fn resume(
        &self,
        _thread: &str,
        _tool_use_id: &str,
        _decision: PermissionDecision,
    ) -> Result<StepOutcome, RunError> {
        Err(RunError::unavailable("the neutral runtime resumes nothing"))
    }
    async fn resume_custom(
        &self,
        _thread: &str,
        _tool_use_id: &str,
        _content: Vec<ContentBlock>,
        _is_error: bool,
    ) -> Result<StepOutcome, RunError> {
        Err(RunError::unavailable("the neutral runtime resumes nothing"))
    }
    fn model(&self) -> String {
        String::new()
    }
}

crate::neutral_role!(RealizationRuntime for NeutralRuntime);
crate::neutral_role!(RealizationEffects for NeutralRuntime);
crate::neutral_role!(ChildRunCoordination for NeutralRuntime);
crate::neutral_role!(SessionCoordinationReads for NeutralRuntime);
crate::neutral_role!(BudgetAccounting for NeutralRuntime);
crate::neutral_role!(StreamingRuns for NeutralRuntime);
crate::neutral_role!(EnvironmentRuntime for NeutralRuntime);
crate::neutral_role!(ThreadReads for NeutralRuntime);
crate::neutral_role!(TerminalCleanup for NeutralRuntime);
crate::neutral_role!(Outcomes for NeutralRuntime);
crate::neutral_role!(LiveInboxAccess for NeutralRuntime);
crate::neutral_role!(CapabilityRuntime for NeutralRuntime);
