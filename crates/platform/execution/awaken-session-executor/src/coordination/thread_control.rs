// @formal surface requirement=session.lifecycle.session_state
// @formal reason: Model-facing child-thread lifecycle tools validate runtime-owned operation coordinates and delegate listing, interruption, and archiving to the Session coordination authority without owning state or quota policy.
//! Decoupled model-facing child-thread lifecycle tools (`list_threads`,
//! `interrupt_agent`, `archive_thread`).
//!
//! These tools depend only on the thin [`SessionThreadControl`] capability port
//! and runtime-owned operation context; Session ownership, quota invariants
//! (`MAX_UNARCHIVED_AGENT_CHILD_THREADS`), and claim fencing remain in the
//! Session application and host adapter.

use std::sync::Arc;

use async_trait::async_trait;
use awaken_runtime_contract::resolved::ToolDescriptor;
use awaken_tool_contract::tool::{
    RawTool, Tool, ToolError, ToolRecoveryCapability, current_tool_operation_context,
};
use serde::{Deserialize, Serialize};

pub(crate) const LIST_THREADS: &str = "list_threads";
pub(crate) const INTERRUPT_AGENT: &str = "interrupt_agent";
pub(crate) const ARCHIVE_THREAD: &str = "archive_thread";
pub(crate) const THREAD_CONTROL_TOOL_IDS: &[&str] =
    &[LIST_THREADS, INTERRUPT_AGENT, ARCHIVE_THREAD];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ChildThreadStatus {
    Active,
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ChildThreadSummary {
    pub(crate) session_thread_id: String,
    pub(crate) agent_id: String,
    pub(crate) status: ChildThreadStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ThreadControlReceipt {
    pub(crate) session_thread_id: String,
    pub(crate) status: ChildThreadStatus,
    pub(crate) accepted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadListRequest {
    pub(crate) include_archived: bool,
    pub(crate) source_run_id: String,
    pub(crate) source_thread_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThreadControlRequest {
    pub(crate) session_thread_id: String,
    pub(crate) source_run_id: String,
    pub(crate) source_thread_id: String,
}

#[async_trait]
pub(crate) trait SessionThreadControl: Send + Sync {
    async fn list_threads(
        &self,
        request: ThreadListRequest,
    ) -> Result<Vec<ChildThreadSummary>, ToolError>;

    async fn interrupt_thread(
        &self,
        request: ThreadControlRequest,
    ) -> Result<ThreadControlReceipt, ToolError>;

    async fn archive_thread(
        &self,
        request: ThreadControlRequest,
    ) -> Result<ThreadControlReceipt, ToolError>;
}

fn require_operation_source(tool_id: &str) -> Result<(String, String), ToolError> {
    let context = current_tool_operation_context().ok_or_else(|| {
        ToolError::DefinitiveFailure(format!(
            "{tool_id} requires runtime-owned operation context"
        ))
    })?;
    let source_run_id = context.run_id.ok_or_else(|| {
        ToolError::DefinitiveFailure(format!("{tool_id} requires a runtime-owned source run"))
    })?;
    let source_thread_id = context.thread_id.ok_or_else(|| {
        ToolError::DefinitiveFailure(format!("{tool_id} requires a runtime-owned source thread"))
    })?;
    Ok((source_run_id.0, source_thread_id.0))
}

#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ListThreadsArgs {
    /// Set `true` to include archived child threads; omit or `false` to inspect only active threads.
    #[serde(default)]
    include_archived: bool,
}

struct ListThreadsTool(Arc<dyn SessionThreadControl>);

#[async_trait]
impl Tool for ListThreadsTool {
    type Args = ListThreadsArgs;
    type Output = Vec<ChildThreadSummary>;
    const ID: &'static str = LIST_THREADS;
    const DESCRIPTION: &'static str = "Inspect child Agent threads in this Session (`session_thread_id`, `agent_id`, `status`: active/archived). Use `list_threads` when thread IDs are unknown—especially after context compaction or to verify an unrecognized/untrusted thread ID. Do NOT call `list_threads` when the exact `session_thread_id` to archive or interrupt is already known, before `send_message(agent_id, ...)` when spawning a predefined roster Agent directly, or in a polling loop waiting for a running peer.";

    async fn call(&self, args: Self::Args) -> Result<Self::Output, ToolError> {
        let (source_run_id, source_thread_id) = require_operation_source(Self::ID)?;
        self.0
            .list_threads(ThreadListRequest {
                include_archived: args.include_archived,
                source_run_id,
                source_thread_id,
            })
            .await
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct InterruptAgentArgs {
    /// Exact `session_thread_id` of the running child thread to interrupt.
    session_thread_id: String,
}

struct InterruptAgentTool(Arc<dyn SessionThreadControl>);

#[async_trait]
impl Tool for InterruptAgentTool {
    type Args = InterruptAgentArgs;
    type Output = ThreadControlReceipt;
    const ID: &'static str = INTERRUPT_AGENT;
    const DESCRIPTION: &'static str = "Interrupt a currently running child Agent thread (`session_thread_id`) when it is stuck, off-track, or superseded by new requirements. The thread stays alive so you can redirect it with `send_message(session_thread_id, ...)` or retire it with `archive_thread`. Do not use this on finished or archived threads.";

    fn recovery_capability(&self) -> ToolRecoveryCapability {
        ToolRecoveryCapability::DurableRequest
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, ToolError> {
        let session_thread_id = args.session_thread_id.trim();
        if session_thread_id.is_empty() {
            return Err(ToolError::InvalidArguments(
                "interrupt_agent: `session_thread_id` is required".into(),
            ));
        }
        let (source_run_id, source_thread_id) = require_operation_source(Self::ID)?;
        self.0
            .interrupt_thread(ThreadControlRequest {
                session_thread_id: session_thread_id.to_owned(),
                source_run_id,
                source_thread_id,
            })
            .await
    }
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct ArchiveThreadArgs {
    /// Exact `session_thread_id` of the completed or unneeded child thread to archive permanently.
    session_thread_id: String,
}

struct ArchiveThreadTool(Arc<dyn SessionThreadControl>);

#[async_trait]
impl Tool for ArchiveThreadTool {
    type Args = ArchiveThreadArgs;
    type Output = ThreadControlReceipt;
    const ID: &'static str = ARCHIVE_THREAD;
    const DESCRIPTION: &'static str = "Permanently archive a finished or unneeded child Agent thread (`session_thread_id`) to free one of the Session's active child-thread slots. Archived threads become read-only and cannot receive further `send_message` calls; use `interrupt_agent` instead if you still plan to send follow-up instructions.";

    fn recovery_capability(&self) -> ToolRecoveryCapability {
        ToolRecoveryCapability::DurableRequest
    }

    async fn call(&self, args: Self::Args) -> Result<Self::Output, ToolError> {
        let session_thread_id = args.session_thread_id.trim();
        if session_thread_id.is_empty() {
            return Err(ToolError::InvalidArguments(
                "archive_thread: `session_thread_id` is required".into(),
            ));
        }
        let (source_run_id, source_thread_id) = require_operation_source(Self::ID)?;
        self.0
            .archive_thread(ThreadControlRequest {
                session_thread_id: session_thread_id.to_owned(),
                source_run_id,
                source_thread_id,
            })
            .await
    }
}

pub(crate) fn thread_control_descriptors() -> Vec<ToolDescriptor> {
    vec![
        ToolDescriptor::for_tool::<ListThreadsTool>("session-thread-control"),
        ToolDescriptor::for_tool::<InterruptAgentTool>("session-thread-control"),
        ToolDescriptor::for_tool::<ArchiveThreadTool>("session-thread-control"),
    ]
}

pub(crate) fn thread_control_tools(
    control: Arc<dyn SessionThreadControl>,
) -> Vec<Arc<dyn RawTool>> {
    vec![
        awaken_ext_builtin_tools::erase(ListThreadsTool(control.clone())),
        awaken_ext_builtin_tools::erase(InterruptAgentTool(control.clone())),
        awaken_ext_builtin_tools::erase(ArchiveThreadTool(control)),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::{run::Id as RunId, thread::Id as ThreadId};
    use awaken_sync::LeafLock;
    use awaken_tool_contract::tool::{ToolCall, ToolOperationContext, with_tool_operation_context};

    struct FakeThreadControl {
        threads: LeafLock<Vec<ChildThreadSummary>>,
        interrupted: LeafLock<Vec<String>>,
    }

    #[async_trait]
    impl SessionThreadControl for FakeThreadControl {
        async fn list_threads(
            &self,
            request: ThreadListRequest,
        ) -> Result<Vec<ChildThreadSummary>, ToolError> {
            assert_eq!(request.source_thread_id, "sesn_primary");
            Ok(self
                .threads
                .lock()
                .iter()
                .filter(|t| request.include_archived || t.status != ChildThreadStatus::Archived)
                .cloned()
                .collect())
        }

        async fn interrupt_thread(
            &self,
            request: ThreadControlRequest,
        ) -> Result<ThreadControlReceipt, ToolError> {
            self.interrupted
                .lock()
                .push(request.session_thread_id.clone());
            Ok(ThreadControlReceipt {
                session_thread_id: request.session_thread_id,
                status: ChildThreadStatus::Active,
                accepted: true,
            })
        }

        async fn archive_thread(
            &self,
            request: ThreadControlRequest,
        ) -> Result<ThreadControlReceipt, ToolError> {
            let mut guard = self.threads.lock();
            let thread = guard
                .iter_mut()
                .find(|t| t.session_thread_id == request.session_thread_id)
                .ok_or_else(|| ToolError::InvalidArguments("thread not found".into()))?;
            thread.status = ChildThreadStatus::Archived;
            Ok(ThreadControlReceipt {
                session_thread_id: request.session_thread_id,
                status: ChildThreadStatus::Archived,
                accepted: true,
            })
        }
    }

    fn op_ctx(run: &str, thread: &str) -> ToolOperationContext {
        ToolOperationContext {
            run_id: Some(RunId(run.into())),
            thread_id: Some(ThreadId(thread.into())),
            call_id: Some("call_1".into()),
            operation_id: "op_1".into(),
            execution_scope: None,
        }
    }

    #[tokio::test]
    async fn thread_control_tools_require_operation_context_and_delegate_cleanly() {
        let control = Arc::new(FakeThreadControl {
            threads: LeafLock::new(vec![ChildThreadSummary {
                session_thread_id: "sthr_child_1".into(),
                agent_id: "reviewer".into(),
                status: ChildThreadStatus::Active,
            }]),
            interrupted: LeafLock::new(Vec::new()),
        });
        let tools = thread_control_tools(control.clone());
        let find = |id: &str| tools.iter().find(|t| t.id() == id).unwrap().clone();

        // Missing operation context fails closed.
        assert!(
            find(LIST_THREADS)
                .invoke(ToolCall {
                    call_id: "c0".into(),
                    tool_id: LIST_THREADS.into(),
                    arguments: serde_json::json!({}),
                })
                .await
                .is_err()
        );

        // Blank session_thread_id fails with InvalidArguments.
        assert!(
            with_tool_operation_context(
                op_ctx("run_1", "sesn_primary"),
                find(ARCHIVE_THREAD).invoke(ToolCall {
                    call_id: "c1".into(),
                    tool_id: ARCHIVE_THREAD.into(),
                    arguments: serde_json::json!({"session_thread_id": "   "}),
                }),
            )
            .await
            .is_err()
        );

        // Interrupt and archive flow cleanly with operation context.
        let int_out = with_tool_operation_context(
            op_ctx("run_1", "sesn_primary"),
            find(INTERRUPT_AGENT).invoke(ToolCall {
                call_id: "c2".into(),
                tool_id: INTERRUPT_AGENT.into(),
                arguments: serde_json::json!({"session_thread_id": "sthr_child_1"}),
            }),
        )
        .await
        .unwrap();
        assert!(!int_out.is_error);
        assert_eq!(control.interrupted.lock().as_slice(), ["sthr_child_1"]);

        let arch_out = with_tool_operation_context(
            op_ctx("run_1", "sesn_primary"),
            find(ARCHIVE_THREAD).invoke(ToolCall {
                call_id: "c3".into(),
                tool_id: ARCHIVE_THREAD.into(),
                arguments: serde_json::json!({"session_thread_id": "sthr_child_1"}),
            }),
        )
        .await
        .unwrap();
        assert!(!arch_out.is_error);

        let active_list = with_tool_operation_context(
            op_ctx("run_1", "sesn_primary"),
            find(LIST_THREADS).invoke(ToolCall {
                call_id: "c4".into(),
                tool_id: LIST_THREADS.into(),
                arguments: serde_json::json!({"include_archived": false}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(active_list.text(), "[]");

        let all_list = with_tool_operation_context(
            op_ctx("run_1", "sesn_primary"),
            find(LIST_THREADS).invoke(ToolCall {
                call_id: "c5".into(),
                tool_id: LIST_THREADS.into(),
                arguments: serde_json::json!({"include_archived": true}),
            }),
        )
        .await
        .unwrap();
        assert!(all_list.text().contains("sthr_child_1"));
    }

    struct LocalThreadControlApp {
        threads: LeafLock<Vec<awaken_session_execution_contract::SessionChildThreadSummary>>,
        interrupted: LeafLock<Vec<String>>,
        calls: std::sync::atomic::AtomicUsize,
    }

    #[async_trait]
    impl awaken_session_execution_contract::SessionAgentCoordination for LocalThreadControlApp {
        async fn prepare_prepared_session_run_activity(
            &self,
            _: &awaken_session_types::SessionId,
            _: &str,
            _: &RunId,
            _: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        ) -> Result<
            Option<awaken_session_types::SessionRevision>,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }

        async fn admit_prepared_session_run_activity(
            &self,
            _: &awaken_session_types::SessionId,
            _: &RunId,
            _: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
            _: awaken_session_execution_contract::PreparedSessionRunActivity,
        ) -> Result<
            awaken_session_execution_contract::SessionRunActivityAdmission,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }

        async fn admit_session_run_activity(
            &self,
            _: &awaken_session_types::SessionId,
            _: &str,
            _: &RunId,
            _: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        ) -> Result<
            awaken_session_execution_contract::SessionRunActivityAdmission,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }

        async fn admit_session_model_request(
            &self,
            _: &awaken_session_types::SessionId,
            _: &ThreadId,
            _: &RunId,
        ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
            unreachable!()
        }

        async fn list_session_agents(
            &self,
            _: &awaken_session_types::SessionId,
        ) -> Result<
            Vec<awaken_session_execution_contract::SessionAgentRosterEntry>,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }

        async fn send_session_agent_message(
            &self,
            _: awaken_session_execution_contract::SessionAgentMessageCommand,
        ) -> Result<
            awaken_session_execution_contract::SessionAgentMessageReceipt,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }

        async fn settle_session_agent_boundary(
            &self,
            _: awaken_session_execution_contract::SessionAgentBoundaryCommand,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            unreachable!()
        }

        async fn finalize_session_agent_boundary(
            &self,
            _: awaken_session_execution_contract::SessionAgentBoundaryCommand,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            unreachable!()
        }

        async fn interrupt_session_thread(
            &self,
            _: &awaken_session_types::SessionId,
            child_thread_id: &ThreadId,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.interrupted.lock().push(child_thread_id.0.clone());
            Ok(())
        }

        async fn list_session_child_threads(
            &self,
            _: &awaken_session_types::SessionId,
            include_archived: bool,
        ) -> Result<
            Vec<awaken_session_execution_contract::SessionChildThreadSummary>,
            awaken_runtime_contract::runs::RunError,
        > {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self
                .threads
                .lock()
                .iter()
                .filter(|t| {
                    include_archived
                        || t.status
                            != awaken_session_execution_contract::SessionChildThreadStatus::Archived
                })
                .cloned()
                .collect())
        }

        async fn archive_session_thread(
            &self,
            _: &awaken_session_types::SessionId,
            child_thread_id: &ThreadId,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut guard = self.threads.lock();
            let entry = guard
                .iter_mut()
                .find(|t| t.thread_id == *child_thread_id)
                .ok_or_else(|| {
                    awaken_runtime_contract::runs::RunError::bad_request("thread not found")
                })?;
            entry.status = awaken_session_execution_contract::SessionChildThreadStatus::Archived;
            Ok(())
        }

        async fn reply_session_thread_tool(
            &self,
            _: awaken_session_contract::SessionThreadToolReplyCommand,
        ) -> Result<(), awaken_runtime_contract::runs::RunError> {
            unreachable!()
        }
    }

    #[async_trait]
    impl awaken_session_execution_contract::RetainedSessionAgentCoordination for LocalThreadControlApp {
        async fn admit_claimed_session_model_request(
            &self,
            _: &awaken_session_types::SessionId,
            _: &ThreadId,
            _: &RunId,
            _: awaken_session_application_contract::ClaimedSessionPersistence,
            _: Option<Arc<dyn std::any::Any + Send + Sync>>,
            _: Option<&awaken_session_types::SessionPublicationCondition>,
        ) -> Result<
            awaken_session_execution_contract::SessionModelAdmissionCompletion,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }

        async fn admit_claimed_prepared_session_run_activity(
            &self,
            _: &awaken_session_types::SessionId,
            _: &RunId,
            _: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
            _: awaken_session_execution_contract::PreparedSessionRunActivity,
            _: awaken_session_application_contract::PreparedSessionPersistence,
        ) -> Result<
            awaken_session_execution_contract::SessionRunActivityAdmission,
            awaken_runtime_contract::runs::RunError,
        > {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn host_thread_control_plugin_e2e_fencing_delegation_child_strip_and_claim_rebind() {
        let app = Arc::new(LocalThreadControlApp {
            threads: LeafLock::new(vec![
                awaken_session_execution_contract::SessionChildThreadSummary {
                    thread_id: ThreadId("sthr_c1".into()),
                    agent_id: "auditor".into(),
                    status: awaken_session_execution_contract::SessionChildThreadStatus::Active,
                },
            ]),
            interrupted: LeafLock::new(Vec::new()),
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let binding = awaken_session_execution_contract::SessionApplicationBinding::default();
        let _lifetime = binding
            .bind(
                &awaken_session_execution_contract::SessionApplications::Local {
                    coordination: app.clone(),
                    background_runs: crate::test_application_bindings::fresh(),
                    persistence: crate::test_application_bindings::fresh(),
                },
            )
            .unwrap();
        let endpoint = crate::coordination::CoordinationEndpoint::Local(binding);
        let plugin =
            crate::coordination::thread_control_plugin(endpoint.clone(), "sesn_primary", None);
        let resolve_tool = |p: &Arc<dyn awaken_runtime_contract::plugin::Plugin>, id: &str| {
            p.resolve()
                .dynamic_tools
                .into_iter()
                .find(|t| t.descriptor().id == id)
                .unwrap()
                .into_parts()
                .1
        };

        // 1. Foreign thread is rejected fail-closed BEFORE reaching SessionAgentCoordination.
        assert!(
            with_tool_operation_context(
                op_ctx("run_1", "sthr_child_impostor"),
                resolve_tool(&plugin, LIST_THREADS).invoke(ToolCall {
                    call_id: "bad-src".into(),
                    tool_id: LIST_THREADS.into(),
                    arguments: serde_json::json!({}),
                }),
            )
            .await
            .is_err()
        );
        assert_eq!(app.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // 2. Claimed factory rebinds THREAD_CONTROL_PLUGIN_ID; stale run fails closed, matching run succeeds.
        let mut ctx = awaken_runtime_contract::RuntimeRunContext::new();
        ctx.session_plugins
            .push(crate::coordination::coordination_plugin(
                endpoint.clone(),
                "sesn_primary",
                None,
            ));
        ctx.session_plugins.push(plugin);
        let factory = crate::coordination::claimed_run_context_factory(endpoint, "sesn_primary");
        factory(
            &awaken_worker_contract::RunClaim {
                run_id: RunId("run_claimed".into()),
                owner: "worker-1".into(),
                epoch: 3,
            },
            &mut ctx,
        );
        let rebound = ctx
            .session_plugins
            .iter()
            .find(|p| p.manifest().id == crate::coordination::THREAD_CONTROL_PLUGIN_ID)
            .unwrap()
            .clone();

        // Wrong run_id rejected before hitting app.
        assert!(
            with_tool_operation_context(
                op_ctx("run_other", "sesn_primary"),
                resolve_tool(&rebound, LIST_THREADS).invoke(ToolCall {
                    call_id: "bad-claim".into(),
                    tool_id: LIST_THREADS.into(),
                    arguments: serde_json::json!({}),
                }),
            )
            .await
            .is_err()
        );
        assert_eq!(app.calls.load(std::sync::atomic::Ordering::SeqCst), 0);

        // Matching claim runs full list -> interrupt -> archive -> list(false/true) lifecycle.
        let active = with_tool_operation_context(
            op_ctx("run_claimed", "sesn_primary"),
            resolve_tool(&rebound, LIST_THREADS).invoke(ToolCall {
                call_id: "l1".into(),
                tool_id: LIST_THREADS.into(),
                arguments: serde_json::json!({}),
            }),
        )
        .await
        .unwrap();
        assert!(active.text().contains("sthr_c1"));

        with_tool_operation_context(
            op_ctx("run_claimed", "sesn_primary"),
            resolve_tool(&rebound, INTERRUPT_AGENT).invoke(ToolCall {
                call_id: "i1".into(),
                tool_id: INTERRUPT_AGENT.into(),
                arguments: serde_json::json!({"session_thread_id": "sthr_c1"}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(app.interrupted.lock().as_slice(), ["sthr_c1"]);

        with_tool_operation_context(
            op_ctx("run_claimed", "sesn_primary"),
            resolve_tool(&rebound, ARCHIVE_THREAD).invoke(ToolCall {
                call_id: "a1".into(),
                tool_id: ARCHIVE_THREAD.into(),
                arguments: serde_json::json!({"session_thread_id": "sthr_c1"}),
            }),
        )
        .await
        .unwrap();

        let after_archive = with_tool_operation_context(
            op_ctx("run_claimed", "sesn_primary"),
            resolve_tool(&rebound, LIST_THREADS).invoke(ToolCall {
                call_id: "l2".into(),
                tool_id: LIST_THREADS.into(),
                arguments: serde_json::json!({"include_archived": false}),
            }),
        )
        .await
        .unwrap();
        assert_eq!(after_archive.text(), "[]");

        let with_archived = with_tool_operation_context(
            op_ctx("run_claimed", "sesn_primary"),
            resolve_tool(&rebound, LIST_THREADS).invoke(ToolCall {
                call_id: "l3".into(),
                tool_id: LIST_THREADS.into(),
                arguments: serde_json::json!({"include_archived": true}),
            }),
        )
        .await
        .unwrap();
        assert!(with_archived.text().contains("sthr_c1"));
        assert!(with_archived.text().contains("\"archived\""));

        // 3. child_context strips BOTH coordination and thread_control plugins (depth-1 enforcement).
        let child = crate::coordination::child_context(ctx);
        assert!(
            child.session_plugins.iter().all(|p| {
                let manifest = p.manifest();
                manifest.id != crate::coordination::COORDINATION_PLUGIN_ID
                    && manifest.id != crate::coordination::THREAD_CONTROL_PLUGIN_ID
            }),
            "child context must never inherit coordination or thread-control plugins"
        );

        // 4. Default snapshot does NOT opt into thread_control; explicit declaration does.
        let mut snap = crate::config::server_config(
            "coord",
            "test",
            &Default::default(),
            &Default::default(),
            &[],
            &Default::default(),
            &[],
            awaken_runtime_contract::resolved::ContextPolicy::KeepAll,
        )
        .unwrap();
        assert!(!crate::coordination::snapshot_declares_thread_control(
            Some(&snap)
        ));
        snap.resolved_spec.tool_descriptors = thread_control_descriptors();
        assert!(crate::coordination::snapshot_declares_thread_control(Some(
            &snap
        )));

        // 5. Archiving an unknown thread propagates InvalidArguments from the Session authority.
        let unknown_err = with_tool_operation_context(
            op_ctx("run_claimed", "sesn_primary"),
            resolve_tool(&rebound, ARCHIVE_THREAD).invoke(ToolCall {
                call_id: "a-missing".into(),
                tool_id: ARCHIVE_THREAD.into(),
                arguments: serde_json::json!({"session_thread_id": "sthr_nonexistent"}),
            }),
        )
        .await
        .unwrap_err();
        assert!(matches!(unknown_err, ToolError::InvalidArguments(_)));

        // 6. Remote endpoint fails closed explicitly for all three child-thread tools (no silent fallback).
        let remote_endpoint = crate::coordination::CoordinationEndpoint::Remote {
            control: crate::coordination::test_claimed_control(),
            installed_sessions: std::sync::Weak::new(),
        };
        let remote_plugin = crate::coordination::thread_control_plugin(
            remote_endpoint,
            "sesn_primary",
            Some(awaken_worker_contract::RunClaim {
                run_id: RunId("run_r".into()),
                owner: "worker-r".into(),
                epoch: 1,
            }),
        );
        for (tool_id, args) in [
            (LIST_THREADS, serde_json::json!({})),
            (
                INTERRUPT_AGENT,
                serde_json::json!({"session_thread_id": "sthr_c1"}),
            ),
            (
                ARCHIVE_THREAD,
                serde_json::json!({"session_thread_id": "sthr_c1"}),
            ),
        ] {
            let err = with_tool_operation_context(
                op_ctx("run_r", "sesn_primary"),
                resolve_tool(&remote_plugin, tool_id).invoke(ToolCall {
                    call_id: "r-fail".into(),
                    tool_id: tool_id.into(),
                    arguments: args,
                }),
            )
            .await
            .unwrap_err();
            assert!(
                matches!(err, ToolError::DefinitiveFailure(_)),
                "remote {tool_id} must fail closed explicitly"
            );
        }
    }
}
