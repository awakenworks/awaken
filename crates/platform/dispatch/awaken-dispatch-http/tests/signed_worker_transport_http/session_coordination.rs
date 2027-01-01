// The original wire recorder's ordinary and retained coordination roles.
// Included in the parent namespace; scripts, cases and all authorities stay there.

#[async_trait::async_trait]
impl awaken_session_execution_contract::SessionAgentCoordination for RecordingSessionControl {
    // Fixture rule P1: the signed transport fixture scripts Agent messages without root admission.
    // Prepared preparation refuses without changing any recorded effect.
    async fn prepare_prepared_session_run_activity(
        &self,
        _session: &awaken_session_types::SessionId,
        _agent: &str,
        _run: &awaken_agent_contract::agent::run::Id,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
    ) -> Result<
        Option<awaken_session_types::SessionRevision>,
        awaken_runtime_contract::runs::RunError,
    > {
        Err(awaken_runtime_contract::runs::RunError::unavailable(
            "the signed transport fixture scripts Agent messages without root admission",
        ))
    }

    // Fixture rule P1: the signed transport fixture scripts Agent messages without root admission.
    // Prepared admission refuses without changing any recorded effect.
    async fn admit_prepared_session_run_activity(
        &self,
        _session: &awaken_session_types::SessionId,
        _run: &awaken_agent_contract::agent::run::Id,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        _preparation: awaken_session_execution_contract::PreparedSessionRunActivity,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        awaken_runtime_contract::runs::RunError,
    > {
        Err(awaken_runtime_contract::runs::RunError::unavailable(
            "the signed transport fixture scripts Agent messages without root admission",
        ))
    }

    async fn admit_session_run_activity(
        &self,
        _session_id: &SessionId,
        _agent_id: &str,
        _run_id: &RunId,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        awaken_runtime_contract::runs::RunError,
    > {
        Err(awaken_runtime_contract::runs::RunError::bad_request(
            "signed coordination fixture does not admit Session activity",
        ))
    }

    async fn admit_session_model_request(
        &self,
        _session_id: &SessionId,
        _thread_id: &ThreadId,
        _run_id: &RunId,
    ) -> Result<bool, awaken_runtime_contract::runs::RunError> {
        Err(awaken_runtime_contract::runs::RunError::bad_request(
            "signed coordination fixture does not admit model requests",
        ))
    }

    async fn list_session_agents(
        &self,
        _session_id: &SessionId,
    ) -> Result<
        Vec<awaken_session_execution_contract::SessionAgentRosterEntry>,
        awaken_runtime_contract::runs::RunError,
    > {
        self.agent_lists.fetch_add(1, Ordering::SeqCst);
        Ok(vec![
            awaken_session_execution_contract::SessionAgentRosterEntry {
                agent_id: "researcher".into(),
                name: "Researcher".into(),
                description: Some("remote test agent".into()),
            },
        ])
    }

    async fn send_session_agent_message(
        &self,
        command: awaken_session_execution_contract::SessionAgentMessageCommand,
    ) -> Result<
        awaken_session_execution_contract::SessionAgentMessageReceipt,
        awaken_runtime_contract::runs::RunError,
    > {
        self.agent_messages.lock().unwrap().push(command);
        Ok(
            awaken_session_execution_contract::SessionAgentMessageReceipt {
                thread_id: ThreadId("signed-child-thread".into()),
            },
        )
    }

    async fn settle_session_agent_boundary(
        &self,
        command: awaken_session_execution_contract::SessionAgentBoundaryCommand,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        self.agent_boundaries.lock().unwrap().push(command);
        Ok(())
    }

    async fn finalize_session_agent_boundary(
        &self,
        _command: awaken_session_execution_contract::SessionAgentBoundaryCommand,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        Err(awaken_runtime_contract::runs::RunError::bad_request(
            "signed coordination fixture does not finalize post-Dispatch roots",
        ))
    }

    async fn interrupt_session_thread(
        &self,
        _session_id: &SessionId,
        _child_thread_id: &ThreadId,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        Err(awaken_runtime_contract::runs::RunError::internal(
            "signed Worker transport does not own public Thread interruption",
        ))
    }

    async fn list_session_child_threads(
        &self,
        _session_id: &SessionId,
        _include_archived: bool,
    ) -> Result<
        Vec<awaken_session_execution_contract::SessionChildThreadSummary>,
        awaken_runtime_contract::runs::RunError,
    > {
        Err(awaken_runtime_contract::runs::RunError::internal(
            "signed Worker transport does not own public child-thread listing",
        ))
    }

    async fn archive_session_thread(
        &self,
        _session_id: &SessionId,
        _child_thread_id: &ThreadId,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        Err(awaken_runtime_contract::runs::RunError::internal(
            "signed Worker transport does not own public Thread archiving",
        ))
    }

    async fn reply_session_thread_tool(
        &self,
        _command: awaken_session_contract::SessionThreadToolReplyCommand,
    ) -> Result<(), awaken_runtime_contract::runs::RunError> {
        Err(awaken_runtime_contract::runs::RunError::internal(
            "signed Worker transport does not own public Thread replies",
        ))
    }
}

#[async_trait::async_trait]
impl awaken_session_execution_contract::RetainedSessionAgentCoordination
    for RecordingSessionControl
{
    async fn admit_claimed_prepared_session_run_activity(
        &self,
        _session: &awaken_session_types::SessionId,
        _run: &awaken_agent_contract::RunId,
        _mode: awaken_session_execution_contract::SessionRunActivityAdmissionMode,
        _preparation: awaken_session_execution_contract::PreparedSessionRunActivity,
        _persistence: awaken_session_application_contract::PreparedSessionPersistence,
    ) -> Result<
        awaken_session_execution_contract::SessionRunActivityAdmission,
        awaken_runtime_contract::runs::RunError,
    > {
        Err(awaken_runtime_contract::runs::RunError::unavailable(
            "transport fixture does not implement retained Session activity admission",
        ))
    }

    // M0 None preserves this transport fixture's original script/refusal.
    // M1 Some cannot use a real retained Root and refuses before the script.
    // This is transport coverage, not an App budget or PostgreSQL certificate.
    async fn admit_claimed_session_model_request(
        &self,
        session: &awaken_session_types::SessionId,
        thread: &awaken_agent_contract::agent::thread::Id,
        run: &awaken_agent_contract::agent::run::Id,
        _persistence: awaken_session_application_contract::ClaimedSessionPersistence,
        resource: Option<std::sync::Arc<dyn std::any::Any + Send + Sync>>,
        condition: Option<&awaken_session_types::SessionPublicationCondition>,
    ) -> Result<
        awaken_session_execution_contract::SessionModelAdmissionCompletion,
        awaken_runtime_contract::runs::RunError,
    > {
        if resource.is_some() {
            return Err(awaken_runtime_contract::runs::RunError::unavailable(
                "transport fixture cannot participate in retained model resources",
            ));
        }
        if condition.is_some() {
            return Err(awaken_runtime_contract::runs::RunError::unavailable(
                "transport fixture cannot consume a Session publication condition",
            ));
        }
        awaken_session_execution_contract::SessionAgentCoordination::admit_session_model_request(
            self, session, thread, run,
        )
        .await
        .map(|admitted| {
            awaken_session_execution_contract::SessionModelAdmissionCompletion::new(admitted, None)
        })
    }
}
