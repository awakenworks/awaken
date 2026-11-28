// @formal surface obligation=remote_worker.committed_truth_is_coordinator_owned
// @formal reason: Extracts the existing async authoritative-query capability from LocalCommit;
// @formal reason: no write, synchronous execution projection, backend or selection policy lives here.
//! Read-only async queries of one original committed authority.
use awaken_agent_contract::agent::awaiting::ResumeTicket;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::agent::run::{Id as RunId, Record as RunRecord};
use awaken_agent_contract::agent::state::Command as StateCommand;
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::recovery::RunRecoverySource;
use awaken_agent_contract::thread::read::transcript::{TranscriptPage, TranscriptPageRequest};
use awaken_runtime_contract::runs::RunError;

#[async_trait::async_trait]
pub trait CommittedRunQueries: RunRecoverySource + Send + Sync {
    async fn authoritative_run(&self, run_id: &RunId) -> Result<Option<RunRecord>, String>;

    /// Read the latest Run for one logical Thread from the authority selected by
    /// this adapter. Shared stores must not answer from a process-local
    /// compatibility projection.
    async fn authoritative_latest_run(
        &self,
        thread_id: &ThreadId,
    ) -> Result<Option<RunRecord>, String>;

    async fn authoritative_committed_messages(
        &self,
        thread_id: &ThreadId,
    ) -> Result<Vec<Message>, String>;

    async fn authoritative_transcript_page(
        &self,
        request: &TranscriptPageRequest,
    ) -> Result<TranscriptPage, RunError>;

    /// Read the complete committed state from the selected authority. Shared
    /// stores must bypass a process-local projection because peer commits can
    /// advance usage, tool, and lifecycle cells after this process starts.
    async fn authoritative_committed_state(
        &self,
        thread_id: &ThreadId,
    ) -> Result<Vec<StateCommand>, String>;

    async fn authoritative_open_wait_for_thread(
        &self,
        thread: &ThreadId,
    ) -> Result<Option<(RunId, ResumeTicket)>, String>;
}
