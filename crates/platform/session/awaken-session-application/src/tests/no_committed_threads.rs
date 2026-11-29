//! A Runtime fixture role for tests whose Runtime has committed no Thread.
//!
//! Admission reads the root Thread's commit cursor before opening a Session
//! interval (the interval's span starts after it). The neutral role reports
//! that read as unsupported; a fixture that only records activations instead
//! answers what its Runtime holds: no committed Run, so the cursor is 0.

/// Implement `ThreadReads` for a fixture Runtime that has committed no
/// Thread: ordinary prefix reads answer "nothing committed"; retained-resource
/// reads, model-usage observation and archival remain explicitly unsupported.
macro_rules! no_committed_threads {
    ($ty:ty) => {
        #[async_trait::async_trait]
        impl awaken_session_execution_contract::ThreadReads for $ty {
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

            async fn owns_thread(&self, _thread: &str) -> Result<bool, RunError> {
                Ok(false)
            }

            async fn committed_messages(
                &self,
                _thread: &str,
            ) -> Result<Vec<awaken_agent_contract::agent::message::Message>, RunError> {
                Ok(Vec::new())
            }

            async fn session_thread_recovery_snapshot(
                &self,
                _session_id: &awaken_session_types::SessionId,
                _thread_id: &str,
            ) -> Result<
                Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
                RunError,
            > {
                Ok(None)
            }

            // R0 None preserves the original fixture behavior. R1 Some refuses
            // before any recorded-prefix read; this fake owns no transaction resource.
            async fn session_thread_run_recovery_snapshot(
                &self,
                _session_id: &awaken_session_types::SessionId,
                _thread_id: &str,
                _run_id: &awaken_agent_contract::agent::run::Id,
                resource: Option<::std::sync::Arc<dyn ::std::any::Any + Send + Sync>>,
            ) -> Result<
                Option<awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot>,
                RunError,
            > {
                if resource.is_some() {
                    return Err(::awaken_runtime_contract::runs::RunError::unavailable(
                        "this fixture does not support retained recovery resources",
                    ));
                }
                Ok(None)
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

            async fn session_thread_disposition(
                &self,
                _session_id: &awaken_session_types::SessionId,
                _thread_id: &str,
            ) -> Result<awaken_agent_contract::ThreadDisposition, RunError> {
                Ok(awaken_agent_contract::ThreadDisposition::Active)
            }

            async fn committed_outcome_projection(
                &self,
                _thread: &str,
                _outcome_id: &str,
            ) -> Result<
                Option<awaken_session_execution_contract::CommittedOutcomeProjection>,
                RunError,
            > {
                Ok(None)
            }
        }
    };
}

/// Recorded model fixtures reuse their existing observable ports. R0 ordinary
/// source -> raw root/unique child/current observations; R1 retained resource ->
/// refusal before either port; R2 foreign relationship -> refusal. This helper
/// performs no token sum, active-time calculation, model pricing, Root CAS or
/// admission decision. The real CommittedReads/PG tests own production reads.
pub(super) async fn recorded_model_request_usage<R>(
    runtime: &R,
    session: &awaken_session_types::SessionId,
    current: &awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot,
    resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
) -> Result<Vec<awaken_session_contract::SessionUsage>, awaken_runtime_contract::runs::RunError>
where
    R: awaken_session_execution_contract::BudgetAccounting
        + awaken_session_execution_contract::SessionCoordinationReads
        + ?Sized,
{
    use awaken_runtime_contract::runs::RunError;
    use awaken_session_execution_contract::{BudgetAccounting, SessionCoordinationReads};
    if resource.is_some() {
        return Err(RunError::unavailable(
            "recorded model fixture cannot participate in retained resources",
        ));
    }
    let mut observed = vec![BudgetAccounting::session_usage(runtime, session.as_str()).await?];
    let links = SessionCoordinationReads::coordinated_threads(runtime, session, None).await?;
    if links.iter().any(|link| link.session_id != *session) {
        return Err(RunError::internal(
            "usage query received a coordinated Thread from another Session",
        ));
    }
    let mut included = std::collections::BTreeSet::from([session.to_string()]);
    for link in links {
        if included.insert(link.thread_id.0.clone()) {
            observed.push(
                BudgetAccounting::session_thread_usage(runtime, session, &link.thread_id.0).await?,
            );
        }
    }
    if included.insert(current.thread_id.0.clone()) {
        observed.push(
            BudgetAccounting::session_thread_usage(runtime, session, &current.thread_id.0).await?,
        );
    }
    Ok(observed)
}
