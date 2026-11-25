// @formal surface requirement=session.multiagent.thread_authority
// @formal reason: Observes usage through the original same-source query policy and relationship
// @formal reason: projector. It has no budget, Root mutation, notification, catalog or lifecycle owner.
//! Committed usage observed after the caller's current-prefix check and input wake.
use super::{CommittedReads, CoordinationReadPurpose, project_committed_coordination};
use awaken_agent_contract::agent::thread::Id as ThreadId;
use awaken_agent_contract::thread::read::recovery::RunRecoverySnapshot;
use awaken_runtime_contract::runs::RunError;
use awaken_session_contract::SessionUsage;
use std::sync::Arc;

impl CommittedReads {
    pub(super) async fn model_request_usage(
        &self,
        session: &awaken_session_types::SessionId,
        current: &RunRecoverySnapshot,
        resource: Option<Arc<dyn std::any::Any + Send + Sync>>,
    ) -> Result<Vec<SessionUsage>, RunError> {
        let queries = self
            .source
            .open_claimed_queries(session.as_str(), resource)
            .await?;
        let root_thread = ThreadId(session.to_string());
        // A child can remain live after the latest root Run ended. The root
        // query selects actual authority, not a synthetic claimed Run or a
        // latest-live policy that would erase legitimate child relationships.
        let root = if current.thread_id == root_thread {
            Some(std::borrow::Cow::Borrowed(current))
        } else {
            match queries
                .authoritative_latest_run(&root_thread)
                .await
                .map_err(RunError::internal)?
            {
                Some(latest) => Some(std::borrow::Cow::Owned(
                    queries
                        .recovery_snapshot(&root_thread, &latest.id)
                        .await
                        .map_err(|error| RunError::internal(error.to_string()))?,
                )),
                None => None,
            }
        };
        if root
            .as_ref()
            .is_some_and(|root| root.thread_id != root_thread)
        {
            return Err(RunError::internal(
                "model usage received another Session root prefix",
            ));
        }
        let links = match root.as_deref() {
            Some(root) => {
                project_committed_coordination(
                    session,
                    None,
                    root,
                    CoordinationReadPurpose::Relationships,
                )?
                .links
            }
            None => Vec::new(),
        };
        if links.iter().any(|link| link.session_id != session) {
            return Err(RunError::internal(
                "usage query received a coordinated Thread from another Session",
            ));
        }
        let usage_from_state = |state: &[awaken_agent_contract::agent::state::Command]| {
            SessionUsage::from_thread_usage(
                awaken_agent_contract::thread::usage::ThreadUsage::from_committed_state(state),
            )
        };
        // Retain the original authoritative State query policy rather than
        // a synchronous compatibility projection. The prefix supplies only
        // relationship/Run facts; retained reads share that exact RR source.
        let root_usage = if root.is_some() {
            let state = queries
                .authoritative_committed_state(&root_thread)
                .await
                .map_err(RunError::internal)?;
            usage_from_state(&state)
        } else {
            SessionUsage::default()
        };
        let mut observed = vec![root_usage];
        let mut included = std::collections::BTreeSet::from([root_thread.0.clone()]);
        for link in links {
            if !included.insert(link.thread_id.0.clone()) {
                continue;
            }
            if link.thread_id == current.thread_id
                || queries
                    .authoritative_latest_run(&link.thread_id)
                    .await
                    .map_err(RunError::internal)?
                    .is_some()
            {
                let state = queries
                    .authoritative_committed_state(&link.thread_id)
                    .await
                    .map_err(RunError::internal)?;
                observed.push(usage_from_state(&state));
            } else {
                observed.push(SessionUsage::default());
            }
        }
        // The exact currently admitted child may precede its parent receipt.
        // Include its usage once, without rediscovering links or requiring a
        // receipt which the original admission law did not need.
        if included.insert(current.thread_id.0.clone()) {
            let state = queries
                .authoritative_committed_state(&current.thread_id)
                .await
                .map_err(RunError::internal)?;
            observed.push(usage_from_state(&state));
        }
        Ok(observed)
    }
}
