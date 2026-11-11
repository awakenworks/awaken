// @formal entrypoint memory_extraction.unknown_execution_never_reenters_retry
//! Durable Memory extraction aggregate and repository port.
//!
//! Extraction is Memory extension work triggered by a committed terminal Run. It
//! is not Session protocol state, part of the Memory resource aggregate, or an
//! authorization decision. The intent therefore carries only the already-selected
//! Workspace, physical Session affinity, MemoryStore identity/config version,
//! secret-free extractor snapshot and input. The immutable transcript snapshot
//! retains the logical Thread identity; delegated children may therefore share a
//! parent Session without creating a second commit partition.
//! No authorization principal, API key, Project/WorkUnit identity, or raw
//! credential material crosses this boundary. The complete executable snapshot
//! may carry secret-free permission policy and credential references.
//! Request content attribution is a neutral SDK id, not an authorization grant.

use async_trait::async_trait;
use awaken_agent_contract::agent::message::Message;
use awaken_agent_contract::thread::read::transcript::{
    TranscriptRange, TranscriptSliceSpec, TranscriptSnapshot, TranscriptSnapshotRef,
};
use serde::{Deserialize, Serialize};

mod types;
pub use types::*;

/// Recoverable application intent keyed by one terminal commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryExtractionIntent {
    pub intent_id: String,
    pub idempotency_key: String,
    pub workspace_id: String,
    /// Physical Session whose frozen Memory binding owns the extraction.
    ///
    /// The logical Thread remains `transcript_snapshot.thread_id`. Legacy range
    /// intents have no snapshot and therefore use this same id for both roles.
    /// Embedded auxiliary commits also use it; an explicitly selected
    /// `execution.commit_scope` may use the auxiliary Thread's own partition.
    pub session_id: String,
    pub terminal_commit_id: String,
    pub memory_store_id: String,
    pub memory_config_version: u64,
    /// Half-open committed transcript range owned by this intent.
    #[serde(default)]
    pub transcript_start: usize,
    #[serde(default)]
    pub transcript_end: usize,
    /// Immutable identity of the committed Thread prefix this intent observed.
    /// Legacy intents omit it and retain only the materialized transcript below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_snapshot: Option<TranscriptSnapshotRef>,
    /// Domain-selected half-open windows over `transcript_snapshot`.
    #[serde(default)]
    pub transcript_ranges: Vec<TranscriptRange>,
    /// Materialized window cache. The snapshot/ranges are authoritative for new
    /// intents; retaining the selected messages makes extraction independent of
    /// cache eviction and keeps legacy serialized intents recoverable.
    pub transcript: Vec<Message>,
    /// Stable ordinary Agent Run identity used by every retry.
    #[serde(default)]
    pub auxiliary_thread_id: String,
    #[serde(default)]
    pub auxiliary_run_id: String,
    /// The first accepted read partition and content attribution. Legacy JSON
    /// omits this field and keeps its original embedded execution semantics.
    #[serde(default, skip_serializing_if = "MemoryExtractionExecution::is_default")]
    execution: MemoryExtractionExecution,
    pub extractor: MemoryExtractorSnapshot,
    pub status: MemoryExtractionStatus,
    pub attempts: u32,
    pub revision: u64,
    pub claim_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claim_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at_unix_ms: Option<u64>,
    #[serde(default)]
    pub mutations: Vec<MemoryExtractionMutation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<MemoryExtractionReceipt>,
    /// Secret-free proof that the current claim realized its frozen extractor
    /// credential through the selected mechanism. This belongs to the same
    /// durable aggregate as the extraction claim; a relay-local/process-local
    /// receipt would not survive recovery or fence a stale claimant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub credential_realizations: Vec<CredentialRealizationToken>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl MemoryExtractionIntent {
    #[allow(clippy::too_many_arguments)]
    pub fn new_range(
        intent_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        workspace_id: impl Into<String>,
        session_id: impl Into<String>,
        terminal_commit_id: impl Into<String>,
        memory_store_id: impl Into<String>,
        memory_config_version: u64,
        transcript_start: usize,
        transcript_end: usize,
        transcript: Vec<Message>,
        extractor: MemoryExtractorSnapshot,
    ) -> Result<Self, MemoryExtractionError> {
        let intent_id = intent_id.into();
        let intent = Self {
            intent_id: intent_id.clone(),
            idempotency_key: idempotency_key.into(),
            workspace_id: workspace_id.into(),
            session_id: session_id.into(),
            terminal_commit_id: terminal_commit_id.into(),
            memory_store_id: memory_store_id.into(),
            memory_config_version,
            transcript_start,
            transcript_end,
            transcript_snapshot: None,
            transcript_ranges: Vec::new(),
            transcript,
            auxiliary_thread_id: format!("{intent_id}/agent"),
            auxiliary_run_id: format!("{intent_id}/agent/run"),
            execution: MemoryExtractionExecution::default(),
            extractor,
            status: MemoryExtractionStatus::Pending,
            attempts: 0,
            revision: 0,
            claim_generation: 0,
            claim_owner: None,
            lease_expires_at_unix_ms: None,
            mutations: Vec::new(),
            receipt: None,
            credential_realizations: Vec::new(),
            last_error: None,
        };
        intent.validate()?;
        Ok(intent)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_snapshot(
        intent_id: impl Into<String>,
        idempotency_key: impl Into<String>,
        workspace_id: impl Into<String>,
        session_id: impl Into<String>,
        terminal_commit_id: impl Into<String>,
        memory_store_id: impl Into<String>,
        memory_config_version: u64,
        snapshot: TranscriptSnapshotRef,
        ranges: Vec<TranscriptRange>,
        transcript: Vec<Message>,
        extractor: MemoryExtractorSnapshot,
    ) -> Result<Self, MemoryExtractionError> {
        let intent_id = intent_id.into();
        let start = ranges.first().map_or(snapshot.end_seq, |range| range.start);
        let end = snapshot.end_seq;
        let transcript_start = usize::try_from(start).map_err(|_| {
            MemoryExtractionError::Invalid("transcript range start exceeds usize".into())
        })?;
        let transcript_end = usize::try_from(end).map_err(|_| {
            MemoryExtractionError::Invalid("transcript range end exceeds usize".into())
        })?;
        let cached_len = transcript.len();
        let mut intent = Self::new_range(
            intent_id.clone(),
            idempotency_key,
            workspace_id,
            session_id,
            terminal_commit_id,
            memory_store_id,
            memory_config_version,
            0,
            cached_len,
            transcript,
            extractor,
        )?;
        intent.transcript_start = transcript_start;
        intent.transcript_end = transcript_end;
        intent.transcript_snapshot = Some(snapshot);
        intent.transcript_ranges = ranges;
        intent.auxiliary_thread_id = format!("{intent_id}/agent");
        intent.auxiliary_run_id = format!("{intent_id}/agent/run");
        intent.validate()?;
        Ok(intent)
    }

    pub fn validate(&self) -> Result<(), MemoryExtractionError> {
        for (name, value) in [
            ("intent_id", self.intent_id.as_str()),
            ("idempotency_key", self.idempotency_key.as_str()),
            ("workspace_id", self.workspace_id.as_str()),
            ("session_id", self.session_id.as_str()),
            ("terminal_commit_id", self.terminal_commit_id.as_str()),
            ("memory_store_id", self.memory_store_id.as_str()),
            (
                "extractor.agent_id",
                self.extractor.agent.root_agent_id.0.as_str(),
            ),
            (
                "extractor.model_ref",
                self.extractor
                    .agent
                    .resolved_spec
                    .model_binding
                    .binding()
                    .identity()
                    .1,
            ),
        ] {
            if value.trim().is_empty() {
                return Err(MemoryExtractionError::Invalid(format!(
                    "{name} must not be empty"
                )));
            }
        }
        if self.memory_config_version == 0 {
            return Err(MemoryExtractionError::Invalid(
                "memory_config_version must be positive".into(),
            ));
        }
        let legacy_range =
            self.transcript_start == 0 && self.transcript_end == 0 && !self.transcript.is_empty();
        if self.transcript_snapshot.is_none()
            && !legacy_range
            && (self.transcript_end < self.transcript_start
                || self.transcript_end - self.transcript_start != self.transcript.len())
        {
            return Err(MemoryExtractionError::Invalid(
                "transcript range must match the captured messages".into(),
            ));
        }
        if let Some(snapshot) = &self.transcript_snapshot {
            // A delegated child retains its logical Thread in the snapshot while
            // `session_id` names the parent physical commit partition. The slice
            // contract validates the logical identity and ranges without
            // collapsing those two authorities back into one id.
            TranscriptSliceSpec {
                snapshot: snapshot.clone(),
                ranges: self.transcript_ranges.clone(),
            }
            .validate()
            .map_err(|error| MemoryExtractionError::Invalid(error.to_string()))?;
            let selected = self
                .transcript_ranges
                .iter()
                .try_fold(0_u64, |total, range| {
                    total.checked_add(range.end - range.start)
                });
            let Some(selected) = selected else {
                return Err(MemoryExtractionError::Invalid(
                    "selected transcript length overflow".into(),
                ));
            };
            if usize::try_from(selected).ok() != Some(self.transcript.len()) {
                return Err(MemoryExtractionError::Invalid(
                    "materialized transcript cache must match the selected ranges".into(),
                ));
            }
        }
        if self.mutations.iter().any(|mutation| {
            mutation.path.trim().is_empty() || mutation.target_sha256.trim().is_empty()
        }) {
            return Err(MemoryExtractionError::Invalid(
                "extraction mutations require a path and target hash".into(),
            ));
        }
        match self.status {
            MemoryExtractionStatus::Pending | MemoryExtractionStatus::Claimed
                if !self.mutations.is_empty() || self.receipt.is_some() =>
            {
                return Err(MemoryExtractionError::Invalid(
                    "pre-extraction intent cannot contain mutations or a receipt".into(),
                ));
            }
            MemoryExtractionStatus::Extracted if self.receipt.is_some() => {
                return Err(MemoryExtractionError::Invalid(
                    "extracted intent cannot contain a storage receipt".into(),
                ));
            }
            MemoryExtractionStatus::Stored | MemoryExtractionStatus::Completed
                if self.receipt.is_none() =>
            {
                return Err(MemoryExtractionError::Invalid(
                    "stored intent requires a storage receipt".into(),
                ));
            }
            MemoryExtractionStatus::ExecutionIndeterminate
                if !self.mutations.is_empty() || self.receipt.is_some() =>
            {
                return Err(MemoryExtractionError::Invalid(
                    "indeterminate execution cannot fabricate mutations or a receipt".into(),
                ));
            }
            _ => {}
        }
        if let Some(receipt) = &self.receipt {
            Self::validate_receipt(&self.mutations, receipt)?;
        }
        for receipt in &self.credential_realizations {
            if receipt.claim_epoch() != self.claim_generation {
                return Err(MemoryExtractionError::Invalid(
                    "credential realization must belong to the current extraction claim".into(),
                ));
            }
        }
        if self.status.is_terminal()
            && (self.claim_owner.is_some() || self.lease_expires_at_unix_ms.is_some())
        {
            return Err(MemoryExtractionError::Invalid(
                "terminal intent cannot retain a claim".into(),
            ));
        }
        Ok(())
    }

    fn validate_receipt(
        mutations: &[MemoryExtractionMutation],
        receipt: &MemoryExtractionReceipt,
    ) -> Result<(), MemoryExtractionError> {
        let matches = mutations.len() == receipt.mutations.len()
            && mutations
                .iter()
                .zip(&receipt.mutations)
                .all(|(mutation, stored)| {
                    mutation.path == stored.path && mutation.target_sha256 == stored.target_sha256
                });
        if matches {
            Ok(())
        } else {
            Err(MemoryExtractionError::Invalid(
                "receipt must match every proposed mutation".into(),
            ))
        }
    }

    /// Whether two values describe the same immutable request. Lifecycle fields
    /// deliberately do not participate: redelivery after an intent advanced must
    /// still resolve to `Existing`, not an idempotency conflict.
    #[must_use]
    pub fn same_request(&self, other: &Self) -> bool {
        self.intent_id == other.intent_id
            && self.idempotency_key == other.idempotency_key
            && self.workspace_id == other.workspace_id
            && self.session_id == other.session_id
            && self.terminal_commit_id == other.terminal_commit_id
            && self.memory_store_id == other.memory_store_id
            && self.memory_config_version == other.memory_config_version
            && self.transcript_start == other.transcript_start
            && self.transcript_cursor() == other.transcript_cursor()
            && self.transcript_snapshot == other.transcript_snapshot
            && self.transcript_ranges == other.transcript_ranges
            && self.transcript == other.transcript
            && self.auxiliary_thread_id() == other.auxiliary_thread_id()
            && self.auxiliary_run_id() == other.auxiliary_run_id()
            && self.execution == other.execution
            && self.extractor == other.extractor
    }

    /// Logical Thread whose committed transcript is being extracted.
    ///
    /// Snapshot-backed intents retain this independently from the physical
    /// parent Session. Legacy range intents predate snapshot identity and were
    /// always Session-root work, so `session_id` is their compatible fallback.
    #[must_use]
    pub fn logical_thread_id(&self) -> &str {
        self.transcript_snapshot
            .as_ref()
            .map_or(self.session_id.as_str(), |snapshot| {
                snapshot.thread_id.0.as_str()
            })
    }

    /// Durable cursor after this intent's captured transcript. Legacy serialized
    /// intents predate explicit ranges and therefore own their full transcript.
    #[must_use]
    pub fn transcript_cursor(&self) -> usize {
        if self.transcript_end == 0 && !self.transcript.is_empty() {
            self.transcript.len()
        } else {
            self.transcript_end
        }
    }

    /// Stable auxiliary Thread identity, derived for legacy intents that predate
    /// the explicit serialized field.
    #[must_use]
    pub fn auxiliary_thread_id(&self) -> String {
        if self.auxiliary_thread_id.trim().is_empty() {
            format!("{}/agent", self.intent_id)
        } else {
            self.auxiliary_thread_id.clone()
        }
    }

    /// Stable auxiliary Run identity, derived for legacy intents that predate
    /// the explicit serialized field.
    #[must_use]
    pub fn auxiliary_run_id(&self) -> String {
        if self.auxiliary_run_id.trim().is_empty() {
            format!("{}/agent/run", self.intent_id)
        } else {
            self.auxiliary_run_id.clone()
        }
    }

    /// The one committed partition this frozen intent selects. Recovery never
    /// probes both partitions or infers execution placement from an empty read.
    #[must_use]
    pub fn auxiliary_commit_thread_id(&self) -> String {
        match self.execution.commit_scope {
            MemoryExtractionCommitScope::Session => self.session_id.clone(),
            MemoryExtractionCommitScope::AuxiliaryThread => self.auxiliary_thread_id(),
        }
    }

    #[must_use]
    pub fn execution(&self) -> &MemoryExtractionExecution {
        &self.execution
    }

    /// Select execution facts before the first execution admission. A changed
    /// choice advances this same intent's revision, so a virgin legacy row can
    /// be CAS-prepared without racing its first claim. Progressed work refuses
    /// relocation; ordinary lifecycle commands retain the frozen choice.
    pub fn with_execution(
        self,
        execution: MemoryExtractionExecution,
    ) -> Result<Self, MemoryExtractionError> {
        self.selected_execution(execution)?.ok_or_else(|| {
            MemoryExtractionError::Invalid(
                "execution facts can only be selected before the first extraction admission".into(),
            )
        })
    }

    /// The same aggregate selection law serves construction and the
    /// controller's CAS preparation. Started work keeps its existing choice.
    fn selected_execution(
        mut self,
        execution: MemoryExtractionExecution,
    ) -> Result<Option<Self>, MemoryExtractionError> {
        self.validate()?;
        if self.status != MemoryExtractionStatus::Pending
            || self.revision != 0
            || self.attempts != 0
            || self.claim_generation != 0
            || self.claim_owner.is_some()
            || self.lease_expires_at_unix_ms.is_some()
            || self.last_error.is_some()
        {
            return Ok(None);
        }
        if self.execution != execution {
            self.execution = execution;
            self.bump_revision()?;
        }
        Ok(Some(self))
    }

    /// Acquire or recover the lease for a non-terminal intent.
    pub fn claim(
        &mut self,
        owner: &str,
        now_unix_ms: u64,
        lease_ms: u64,
    ) -> Result<u64, MemoryExtractionError> {
        if owner.trim().is_empty() || lease_ms == 0 {
            return Err(MemoryExtractionError::Invalid(
                "claim owner and positive lease are required".into(),
            ));
        }
        if !self.status.is_recoverable() {
            return Err(MemoryExtractionError::InvalidTransition {
                from: self.status,
                to: MemoryExtractionStatus::Claimed,
            });
        }
        if let Some(expires) = self.lease_expires_at_unix_ms
            && expires > now_unix_ms
        {
            return Err(MemoryExtractionError::LeaseHeld {
                lease_expires_at_unix_ms: expires,
            });
        }
        let expires = now_unix_ms
            .checked_add(lease_ms)
            .ok_or_else(|| MemoryExtractionError::Invalid("claim lease overflow".into()))?;
        self.claim_generation = self
            .claim_generation
            .checked_add(1)
            .ok_or_else(|| MemoryExtractionError::Invalid("claim generation exhausted".into()))?;
        self.attempts = self.attempts.saturating_add(1);
        if self.status == MemoryExtractionStatus::Pending {
            self.status = MemoryExtractionStatus::Claimed;
        }
        self.claim_owner = Some(owner.to_string());
        self.lease_expires_at_unix_ms = Some(expires);
        self.credential_realizations.clear();
        self.last_error = None;
        self.bump_revision()?;
        Ok(self.claim_generation)
    }

    pub fn mark_extracted(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        mutations: Vec<MemoryExtractionMutation>,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        self.require_status(
            MemoryExtractionStatus::Claimed,
            MemoryExtractionStatus::Extracted,
        )?;
        self.mutations = mutations;
        self.status = MemoryExtractionStatus::Extracted;
        self.bump_revision()
    }

    /// Extend the current fenced claim while a slow extractor is still running.
    /// Renewal keeps the same generation and attempt; only the lease/revision move.
    pub fn renew_claim(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        lease_ms: u64,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        if lease_ms == 0 {
            return Err(MemoryExtractionError::Invalid(
                "positive renewal lease is required".into(),
            ));
        }
        self.lease_expires_at_unix_ms = Some(
            now_unix_ms
                .checked_add(lease_ms)
                .ok_or_else(|| MemoryExtractionError::Invalid("claim lease overflow".into()))?,
        );
        self.bump_revision()
    }

    pub fn mark_stored(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        receipt: MemoryExtractionReceipt,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        self.require_status(
            MemoryExtractionStatus::Extracted,
            MemoryExtractionStatus::Stored,
        )?;
        Self::validate_receipt(&self.mutations, &receipt)?;
        self.receipt = Some(receipt);
        self.status = MemoryExtractionStatus::Stored;
        self.bump_revision()
    }

    pub fn complete(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        self.require_status(
            MemoryExtractionStatus::Stored,
            MemoryExtractionStatus::Completed,
        )?;
        self.status = MemoryExtractionStatus::Completed;
        self.clear_claim();
        self.bump_revision()
    }

    /// Release a failed attempt without discarding completed work. A model failure
    /// returns `Claimed -> Pending`; storage/receipt failures retain Extracted or
    /// Stored so recovery resumes at the last durable stage.
    pub fn retry(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        error: impl Into<String>,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        if self.status == MemoryExtractionStatus::Claimed {
            self.status = MemoryExtractionStatus::Pending;
        }
        self.last_error = Some(error.into());
        self.clear_claim();
        self.bump_revision()
    }

    pub fn terminal_fail(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        error: impl Into<String>,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        self.status = MemoryExtractionStatus::TerminalFailed;
        self.last_error = Some(error.into());
        self.clear_claim();
        self.bump_revision()
    }

    /// Retire an extraction whose stable auxiliary Run may have produced an
    /// external effect but has no authoritative terminal observation. The same
    /// intent remains the durable attention record; it must not re-enter the
    /// ordinary retry budget or mint another auxiliary Run identity.
    pub fn mark_execution_indeterminate(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        error: impl Into<String>,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        self.require_status(
            MemoryExtractionStatus::Claimed,
            MemoryExtractionStatus::ExecutionIndeterminate,
        )?;
        self.status = MemoryExtractionStatus::ExecutionIndeterminate;
        self.last_error = Some(error.into());
        self.clear_claim();
        self.bump_revision()
    }

    /// Record one exact credential effect under the live extraction claim.
    /// Replaying the identical receipt is idempotent; a different receipt for the
    /// same candidate/claim is rejected rather than becoming a second truth.
    pub fn record_credential_realization(
        &mut self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
        receipt: CredentialRealizationToken,
    ) -> Result<(), MemoryExtractionError> {
        self.require_claim(owner, generation, now_unix_ms)?;
        if receipt.claim_epoch() != generation {
            return Err(MemoryExtractionError::StaleClaim);
        }
        if let Some(existing) = self.credential_realizations.iter().find(|existing| {
            existing.candidate_fingerprint() == receipt.candidate_fingerprint()
                && existing.claim_epoch() == receipt.claim_epoch()
        }) {
            return if existing == &receipt {
                Ok(())
            } else {
                Err(MemoryExtractionError::Invalid(
                    "conflicting credential realization receipt".into(),
                ))
            };
        }
        self.credential_realizations.push(receipt);
        self.bump_revision()
    }

    fn require_claim(
        &self,
        owner: &str,
        generation: u64,
        now_unix_ms: u64,
    ) -> Result<(), MemoryExtractionError> {
        let valid = self.claim_owner.as_deref() == Some(owner)
            && self.claim_generation == generation
            && self
                .lease_expires_at_unix_ms
                .is_some_and(|expires| expires > now_unix_ms);
        if valid {
            Ok(())
        } else {
            Err(MemoryExtractionError::StaleClaim)
        }
    }

    fn require_status(
        &self,
        expected: MemoryExtractionStatus,
        target: MemoryExtractionStatus,
    ) -> Result<(), MemoryExtractionError> {
        if self.status == expected {
            Ok(())
        } else {
            Err(MemoryExtractionError::InvalidTransition {
                from: self.status,
                to: target,
            })
        }
    }

    fn clear_claim(&mut self) {
        self.claim_owner = None;
        self.lease_expires_at_unix_ms = None;
    }

    fn bump_revision(&mut self) -> Result<(), MemoryExtractionError> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or_else(|| MemoryExtractionError::Invalid("intent revision exhausted".into()))?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutMemoryExtractionOutcome {
    Inserted,
    Existing,
}

/// Persistence port for the intent aggregate. Implementations enforce unique
/// `idempotency_key` and optimistic revision CAS; the application state machine
/// owns lease and transition semantics above this storage boundary.
#[async_trait]
pub trait MemoryExtractionRepository: Send + Sync {
    async fn put_extraction_if_absent(
        &self,
        intent: MemoryExtractionIntent,
    ) -> Result<PutMemoryExtractionOutcome, MemoryExtractionError>;

    async fn get_extraction(
        &self,
        intent_id: &str,
    ) -> Result<Option<MemoryExtractionIntent>, MemoryExtractionError>;

    /// Greatest committed transcript boundary already owned by an intent for the
    /// logical Thread. Pending work counts: once its intent is durable, later
    /// terminal Runs must not capture the same messages again. Delegated siblings
    /// that share one physical Session therefore retain independent cursors.
    async fn extraction_cursor(&self, thread_id: &str) -> Result<usize, MemoryExtractionError>;

    /// Oldest global prefix of non-terminal intents in deterministic scheduling
    /// order. `usize::MAX` requests the exhaustive recoverable set for owners
    /// that must apply a frozen binding predicate outside storage.
    async fn recoverable_extractions(
        &self,
        limit: usize,
    ) -> Result<Vec<MemoryExtractionIntent>, MemoryExtractionError>;

    async fn compare_and_swap_extraction(
        &self,
        expected_revision: u64,
        intent: MemoryExtractionIntent,
    ) -> Result<(), MemoryExtractionError>;
}

/// Runtime environment used by the Memory extension to perform side effects.
///
/// The extension owns ordering, leases, retries, and durable transitions. An
/// embedding Runtime supplies only the concrete extractor and governed content
/// store operations; it cannot alter the extraction state machine.
#[async_trait]
pub trait MemoryExtractionDriver: Send + Sync {
    /// Whether this driver owns the frozen binding carried by `intent`.
    fn accepts(&self, intent: &MemoryExtractionIntent) -> bool;

    /// The partition a pristine intent's extractor uses. The controller freezes
    /// this fact through the existing revision CAS before claiming work; an
    /// already selected or progressed intent retains its original context.
    /// Embedded drivers use the original Session partition.
    fn extraction_commit_scope(&self) -> MemoryExtractionCommitScope {
        MemoryExtractionCommitScope::Session
    }

    /// Revalidate immediately before external IO. A failed dependency observation
    /// remains retryable; it is not proof that the frozen binding was revoked.
    async fn validate_binding(
        &self,
        intent: &MemoryExtractionIntent,
    ) -> Result<(), MemoryExtractionError>;

    /// Execute the pinned Extractor Agent and return deterministic proposed writes.
    async fn extract(&self, intent: &MemoryExtractionIntent) -> MemoryExtractionOutcome;

    /// Apply one proposed write using the mutation's optimistic hashes.
    async fn apply(
        &self,
        intent: &MemoryExtractionIntent,
        mutation: &MemoryExtractionMutation,
    ) -> Result<MemoryMutationReceipt, String>;
}

/// Frozen inputs prepared by an embedding adapter for one terminal Run.
pub struct MemoryTerminalExtractionRequest {
    pub workspace_id: String,
    /// Physical Session/commit partition used by the bound extractor. The
    /// logical Thread is authoritative in `committed_transcript`.
    pub session_id: String,
    pub terminal_run_id: String,
    pub memory_store_id: String,
    pub memory_config_version: u64,
    pub committed_transcript: TranscriptSnapshot,
    pub extractor: MemoryExtractorSnapshot,
    /// Initial execution choice. Exact terminal redelivery retains the already
    /// stored choice, like the Dispatch owner's first-accepted submit options.
    pub execution: MemoryExtractionExecution,
}

/// Embedding adapter used by the Memory-owned terminal observer after it has read
/// the committed Thread transcript. Implementations prepare the frozen extractor
/// and governed content-store binding; they do not decide lifecycle timing.
#[async_trait]
pub trait MemoryTerminalExtraction: Send + Sync {
    async fn extract_terminal(
        &self,
        terminal: &awaken_runtime_contract::terminal::CommittedTerminalRun,
        transcript: TranscriptSnapshot,
    ) -> Result<(), String>;
}

/// Memory Extraction's committed-terminal Runtime extension.
pub struct MemoryTerminalObserver {
    reader: std::sync::Arc<
        dyn awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView,
    >,
    extraction: std::sync::Arc<dyn MemoryTerminalExtraction>,
}

impl MemoryTerminalObserver {
    #[must_use]
    pub fn new(
        reader: std::sync::Arc<
            dyn awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView,
        >,
        extraction: std::sync::Arc<dyn MemoryTerminalExtraction>,
    ) -> Self {
        Self { reader, extraction }
    }
}

#[async_trait]
impl awaken_runtime_contract::terminal::RunTerminalObserver for MemoryTerminalObserver {
    fn observer_id(&self) -> &str {
        "memory-extraction"
    }

    async fn observe(
        &self,
        terminal: &awaken_runtime_contract::terminal::CommittedTerminalRun,
    ) -> Result<(), awaken_runtime_contract::terminal::RunTerminalObserverError> {
        let transcript = self.reader.transcript_snapshot(
            &terminal.thread_id,
            awaken_agent_contract::thread::read::transcript::TranscriptView::RawCommitted,
        );
        self.extraction
            .extract_terminal(terminal, transcript)
            .await
            .map_err(awaken_runtime_contract::terminal::RunTerminalObserverError)
    }
}

mod controller;

/// Operational policy for the at-least-once extraction worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemoryExtractionPolicy {
    pub lease_ms: u64,
    pub heartbeat_ms: u64,
    pub max_attempts: u32,
    pub retry_base_ms: u64,
}

/// Memory-owned application service that advances durable extraction intents.
///
/// A controller is cheap to construct. Correctness lives in the repository CAS
/// and frozen intent, so multiple processes may drive the same binding safely.
pub struct MemoryExtractionController {
    repository: std::sync::Arc<dyn MemoryExtractionRepository>,
    owner: String,
    policy: MemoryExtractionPolicy,
    clock: std::sync::Arc<dyn awaken_time::WallClock>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::message::{Id, Role};
    use awaken_time::WallClockExt as _;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    fn intent() -> MemoryExtractionIntent {
        MemoryExtractionIntent::new_range(
            "extract-1",
            "run-7:terminal-3",
            "ws-a",
            "session-1",
            "terminal-3",
            "memory-1",
            2,
            0,
            1,
            vec![Message::text(Id("m1".into()), Role::User, "remember me")],
            MemoryExtractorSnapshot::host_executor(
                "memory-agent",
                "host",
                "model-config-2",
                "host",
            )
            .expect("literal coordinates"),
        )
        .unwrap()
    }

    #[test]
    fn extractor_snapshot_requires_the_complete_current_storage_shape() {
        // Cause graph / decision table:
        // C1=stored value has the required complete `agent`; C2=only historical
        // `agent_id` + `model` fields exist. Effects: E1=preserve the exact
        // complete snapshot; E2=reject the incomplete shape without inventing
        // publication, policy, tool, plugin, or credential-reference facts.
        // Constraint: `extraction_prompt` remains optional in the current shape.
        // | Rule | C1 | C2 | effect |
        // | R1   | T  | F  | E1     |
        // | R2   | F  | T  | E2     |
        let current = MemoryExtractorSnapshot::host_executor(
            "configured-memory-agent",
            "host",
            "model-config-2",
            "host",
        )
        .expect("literal coordinates");
        let current_json = serde_json::to_value(&current).unwrap();
        let decoded_current: MemoryExtractorSnapshot =
            serde_json::from_value(current_json).unwrap();
        assert_eq!(decoded_current, current, "R1");

        let incomplete_json = serde_json::json!({
            "agent_id": "incomplete-memory-agent",
            "model": awaken_runtime_contract::resolved::ResolvedModelCandidate::host(
                awaken_runtime_contract::resolved::ModelBinding::new(
                    "provider",
                    "model",
                    "host",
                ),
            ),
            "instructions": "incomplete instructions",
            "extraction_prompt": "extract durable facts"
        });
        let error = serde_json::from_value::<MemoryExtractorSnapshot>(incomplete_json)
            .expect_err("R2 incomplete extractor storage must be rejected");
        assert!(error.to_string().contains("agent"), "R2/E2: {error}");
    }

    #[test]
    fn extraction_execution_context_preserves_legacy_shape_and_one_frozen_partition() {
        // Cause/effect matrix: C1 legacy missing execution / explicit context;
        // C2 Session/AuxiliaryThread partition; C3 no subject/subject A/subject B.
        // E1 missing => original parent commit and unknown subject, with the
        // original JSON unchanged. E2 explicit => exactly the selected partition
        // and attribution survive serde and lifecycle changes. E3 malformed or
        // unknown explicit scope is refused rather than treated as legacy.
        let legacy = intent();
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        assert!(legacy_json.get("execution").is_none(), "E1");
        let decoded: MemoryExtractionIntent = serde_json::from_value(legacy_json.clone()).unwrap();
        assert_eq!(
            decoded.auxiliary_commit_thread_id(),
            legacy.session_id,
            "E1"
        );
        assert!(decoded.execution().data_subject_id.is_none(), "E1");
        for scope in [
            MemoryExtractionCommitScope::Session,
            MemoryExtractionCommitScope::AuxiliaryThread,
        ] {
            for subject in [None, Some("subject-a"), Some("subject-b")] {
                let execution = MemoryExtractionExecution {
                    commit_scope: scope,
                    data_subject_id: subject
                        .map(|s| awaken_runtime_contract::DataSubjectId(s.into())),
                };
                let mut selected = intent().with_execution(execution.clone()).unwrap();
                let json = serde_json::to_value(&selected).unwrap();
                if execution.is_default() {
                    assert_eq!(json, legacy_json, "E1");
                }
                let expected_partition = match scope {
                    MemoryExtractionCommitScope::Session => selected.session_id.clone(),
                    MemoryExtractionCommitScope::AuxiliaryThread => selected.auxiliary_thread_id(),
                };
                let restored: MemoryExtractionIntent = serde_json::from_value(json).unwrap();
                assert_eq!(restored.execution(), &execution, "E2");
                assert_eq!(
                    restored.auxiliary_commit_thread_id(),
                    expected_partition,
                    "E2"
                );
                let generation = selected.claim("worker", 100, 50).unwrap();
                assert!(
                    selected
                        .clone()
                        .with_execution(MemoryExtractionExecution::default())
                        .is_err(),
                    "E2 claimed execution cannot relocate"
                );
                assert!(
                    restored.same_request(&selected),
                    "E2 lifecycle is not a second request"
                );
                selected
                    .mark_execution_indeterminate("worker", generation, 110, "unknown")
                    .unwrap();
                assert!(
                    selected
                        .clone()
                        .with_execution(MemoryExtractionExecution::default())
                        .is_err(),
                    "E2 unknown execution cannot relocate"
                );
                assert_eq!(selected.execution(), &execution, "E2");
                assert_eq!(
                    selected.auxiliary_commit_thread_id(),
                    expected_partition,
                    "E2"
                );
            }
        }
        for bad in [
            serde_json::json!({"commit_scope":"unknown"}),
            serde_json::json!({"data_subject_id":"subject-a"}),
            serde_json::json!({"commit_scope":"session","new_authority":true}),
        ] {
            let mut encoded = legacy_json.clone();
            encoded["execution"] = bad;
            assert!(
                serde_json::from_value::<MemoryExtractionIntent>(encoded).is_err(),
                "E3"
            );
        }
    }

    #[test]
    fn execution_context_selection_requires_a_pristine_extraction() {
        // Construction decision table: all seven lifecycle statuses crossed
        // with zero/nonzero revision, attempts and claim generation. Only the
        // valid virgin Pending row may select execution facts. Invalid synthetic
        // lifecycle combinations fail validation; valid progressed intents also
        // refuse relocation. The original caller-owned value is unchanged.
        for status in [
            MemoryExtractionStatus::Pending,
            MemoryExtractionStatus::Claimed,
            MemoryExtractionStatus::Extracted,
            MemoryExtractionStatus::Stored,
            MemoryExtractionStatus::Completed,
            MemoryExtractionStatus::ExecutionIndeterminate,
            MemoryExtractionStatus::TerminalFailed,
        ] {
            for revision in [0, 1] {
                for attempts in [0, 1] {
                    for generation in [0, 1] {
                        let mut candidate = intent();
                        candidate.status = status;
                        candidate.revision = revision;
                        candidate.attempts = attempts;
                        candidate.claim_generation = generation;
                        let execution = MemoryExtractionExecution {
                            commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                            data_subject_id: Some(awaken_runtime_contract::DataSubjectId(
                                "subject-a".into(),
                            )),
                        };
                        let result = candidate.clone().with_execution(execution.clone());
                        let virgin = status == MemoryExtractionStatus::Pending
                            && revision == 0
                            && attempts == 0
                            && generation == 0;
                        assert_eq!(
                            result.is_ok(),
                            virgin,
                            "{status:?}/{revision}/{attempts}/{generation}"
                        );
                        if let Ok(selected) = result {
                            assert_eq!(selected.execution(), &execution);
                            assert_eq!(
                                selected.revision, 1,
                                "selection can use the existing expected-revision CAS"
                            );
                            assert!(
                                !selected.same_request(&candidate),
                                "the direct immutable-request port fences a changed context"
                            );
                        }
                        assert!(candidate.execution().is_default());
                    }
                }
            }
        }
        let mut diagnostic = intent();
        diagnostic.last_error = Some("historical outcome requires observation".into());
        assert!(
            diagnostic
                .with_execution(MemoryExtractionExecution {
                    commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                    data_subject_id: None,
                })
                .is_err(),
            "historical diagnostics cannot be reinterpreted as never executed"
        );
    }

    #[tokio::test]
    async fn terminal_redelivery_retains_the_first_execution_context() {
        // T1 first accepted Session or AuxiliaryThread execution, with/without
        // subject => context persists in the one existing intent. T2 the same
        // terminal is redelivered after another composition chooses different
        // execution facts => Existing with byte-exact original intent, no Run
        // relocation or guessed legacy subject. T3 direct request reuse with
        // changed context => conflict; T4 changed Memory binding => conflict.
        for first in [
            MemoryExtractionExecution::default(),
            MemoryExtractionExecution {
                commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                data_subject_id: Some(awaken_runtime_contract::DataSubjectId("subject-a".into())),
            },
        ] {
            let repository = Arc::new(TestRepository::default());
            let controller = MemoryExtractionController::new(
                repository.clone(),
                "worker",
                awaken_time::system_clock(),
            );
            let request = |execution| MemoryTerminalExtractionRequest {
                workspace_id: "ws-a".into(),
                session_id: "session-1".into(),
                terminal_run_id: "terminal".into(),
                memory_store_id: "memory-1".into(),
                memory_config_version: 2,
                committed_transcript: TranscriptSnapshot::new(
                    awaken_agent_contract::agent::thread::Id("logical-child".into()),
                    awaken_agent_contract::thread::read::transcript::TranscriptView::RawCommitted,
                    vec![Message::text(Id("input".into()), Role::User, "prefers tea")],
                ),
                extractor: intent().extractor,
                execution,
            };
            assert_eq!(
                controller
                    .enqueue_terminal(request(first.clone()))
                    .await
                    .unwrap(),
                PutMemoryExtractionOutcome::Inserted,
                "T1"
            );
            let key = "memory-extraction:logical-child:terminal";
            let original = repository.get_extraction(key).await.unwrap().unwrap();
            assert_eq!(original.execution(), &first, "T1");
            let next = MemoryExtractionExecution {
                commit_scope: if first.commit_scope == MemoryExtractionCommitScope::Session {
                    MemoryExtractionCommitScope::AuxiliaryThread
                } else {
                    MemoryExtractionCommitScope::Session
                },
                data_subject_id: Some(awaken_runtime_contract::DataSubjectId("subject-b".into())),
            };
            assert_eq!(
                controller
                    .enqueue_terminal(request(next.clone()))
                    .await
                    .unwrap(),
                PutMemoryExtractionOutcome::Existing,
                "T2"
            );
            assert_eq!(
                repository.get_extraction(key).await.unwrap().unwrap(),
                original,
                "T2"
            );
            // Deliberately corrupt an incoming value inside this owner-level
            // test: callers cannot mutate the private field through its getter.
            let mut changed_context = original.clone();
            changed_context.execution = next;
            assert!(
                matches!(
                    controller.enqueue(changed_context).await,
                    Err(MemoryExtractionError::IdempotencyConflict(_))
                ),
                "T3"
            );
            let mut changed = request(first);
            changed.memory_store_id = "another-store".into();
            assert!(
                matches!(
                    controller.enqueue_terminal(changed).await,
                    Err(MemoryExtractionError::IdempotencyConflict(_))
                ),
                "T4"
            );
            assert_eq!(
                repository.get_extraction(key).await.unwrap().unwrap(),
                original,
                "T3/T4"
            );
        }
    }

    fn credential_receipt(generation: u64) -> CredentialRealizationToken {
        // The receipt is Platform vocabulary; the SDK holds its encoding.
        CredentialRealizationToken::new(serde_json::json!({
            "candidate_fingerprint": "candidate-a",
            "credential": { "id": "credential-a", "revision": 3 },
            "selected_plaintext_holder": awaken_agent_contract::credential::PlaintextHolder::new(
                awaken_agent_contract::credential::PlaintextBoundary::Worker,
                awaken_agent_contract::credential::SELF_HOSTED_WORKER_TRUST_DOMAIN,
            ),
            "actual_realization_kind": "worker_provider_adapter",
            "claim_epoch": generation,
            "receipt_fingerprint": "sha256:receipt-a",
        }))
        .unwrap()
    }

    #[test]
    fn credential_receipt_is_fenced_idempotent_and_claim_scoped() {
        // Cause graph / decision table:
        // C1=current owner+generation+lease; C2=identical receipt; C3=new claim.
        // | Rule | C1 | C2 | C3 | result                         |
        // | R1   | T  | -  | F  | persist and bump revision      |
        // | R2   | T  | T  | F  | idempotent, no revision change |
        // | R3   | F  | -  | F  | stale-claim rejection          |
        // | R4   | T  | -  | T  | prior-attempt receipt cleared  |
        let mut intent = intent();
        let generation = intent.claim("worker-a", 100, 50).unwrap();
        let receipt = credential_receipt(generation);
        intent
            .record_credential_realization("worker-a", generation, 110, receipt.clone())
            .unwrap();
        let recorded_revision = intent.revision;
        intent
            .record_credential_realization("worker-a", generation, 111, receipt)
            .unwrap();
        assert_eq!(intent.revision, recorded_revision, "R2");
        assert!(
            intent
                .record_credential_realization(
                    "worker-b",
                    generation,
                    112,
                    credential_receipt(generation),
                )
                .is_err(),
            "R3"
        );
        intent.retry("worker-a", generation, 113, "retry").unwrap();
        let next = intent.claim("worker-b", 200, 50).unwrap();
        assert!(next > generation);
        assert!(intent.credential_realizations.is_empty(), "R4");
    }

    #[test]
    fn state_machine_preserves_extracted_and_stored_work_across_retry() {
        let mut intent = intent();
        let generation = intent.claim("worker-a", 100, 50).unwrap();
        assert_eq!(intent.status, MemoryExtractionStatus::Claimed);
        assert_eq!(intent.attempts, 1);
        intent
            .mark_extracted(
                "worker-a",
                generation,
                120,
                vec![MemoryExtractionMutation {
                    path: "/customer.md".into(),
                    content: "Sunday 02:00-04:00".into(),
                    observed_generation: None,
                    target_sha256: "target".into(),
                }],
            )
            .unwrap();
        intent
            .retry("worker-a", generation, 130, "store unavailable")
            .unwrap();
        assert_eq!(intent.status, MemoryExtractionStatus::Extracted);
        assert_eq!(intent.mutations.len(), 1);

        let generation = intent.claim("worker-b", 200, 50).unwrap();
        intent
            .mark_stored(
                "worker-b",
                generation,
                210,
                MemoryExtractionReceipt {
                    stored_at_unix_ms: 210,
                    mutations: vec![MemoryMutationReceipt {
                        path: "/customer.md".into(),
                        target_sha256: "target".into(),
                        already_applied: false,
                    }],
                },
            )
            .unwrap();
        intent
            .retry("worker-b", generation, 220, "receipt publish failed")
            .unwrap();
        assert_eq!(intent.status, MemoryExtractionStatus::Stored);
        assert!(intent.receipt.is_some());

        let generation = intent.claim("worker-c", 300, 50).unwrap();
        intent.complete("worker-c", generation, 310).unwrap();
        assert_eq!(intent.status, MemoryExtractionStatus::Completed);
        assert!(intent.claim_owner.is_none());
    }

    #[test]
    fn execution_indeterminate_is_terminal_and_retains_the_stable_run_identity() {
        // Cause/effect graph: C1 the current claim owns a stable auxiliary Run;
        // C2 its execution is known/unknown; C3 a later worker scans recoverable
        // work. Effects: E1 unknown retires the claim without changing the Run
        // id; E2 it is terminal for automatic scheduling; E3 no mutations or
        // receipt are fabricated; C4 the terminal is serialized and recovered.
        // E4=the typed terminal and stable Run identity survive persistence.
        // Decision rules: R1=C1+unknown=>E1,E2,E3;
        // R2=R1+C4=>E4;
        // R3=C1+known-success is covered by the ordinary Extracted path above.
        let mut intent = intent();
        let run_id = intent.auxiliary_run_id();
        let generation = intent.claim("worker-a", 100, 50).unwrap();

        intent
            .mark_execution_indeterminate(
                "worker-a",
                generation,
                110,
                "remote termination is not observable",
            )
            .unwrap();

        assert_eq!(
            intent.status,
            MemoryExtractionStatus::ExecutionIndeterminate,
            "R1/E1"
        );
        assert!(intent.status.is_terminal(), "R1/E2");
        assert_eq!(intent.auxiliary_run_id(), run_id, "R1/E1");
        assert!(intent.claim_owner.is_none(), "R1/E1");
        assert!(intent.mutations.is_empty(), "R1/E3");
        assert!(intent.receipt.is_none(), "R1/E3");

        let stored = serde_json::to_string(&intent).unwrap();
        let recovered: MemoryExtractionIntent = serde_json::from_str(&stored).unwrap();
        assert_eq!(
            recovered.status,
            MemoryExtractionStatus::ExecutionIndeterminate,
            "R2/E4"
        );
        assert_eq!(recovered.auxiliary_run_id(), run_id, "R2/E4");
        assert_eq!(recovered.last_error, intent.last_error, "R2/E4");
    }

    #[test]
    fn stale_or_live_claims_cannot_advance_the_intent() {
        let mut intent = intent();
        let generation = intent.claim("worker-a", 100, 50).unwrap();
        assert!(matches!(
            intent.claim("worker-b", 120, 50),
            Err(MemoryExtractionError::LeaseHeld { .. })
        ));
        assert_eq!(
            intent.mark_extracted("worker-b", generation, 130, Vec::new()),
            Err(MemoryExtractionError::StaleClaim)
        );
        assert_eq!(
            intent.mark_extracted("worker-a", generation, 151, Vec::new()),
            Err(MemoryExtractionError::StaleClaim)
        );
        let next_generation = intent.claim("worker-b", 151, 50).unwrap();
        assert!(next_generation > generation);
    }

    #[test]
    fn renewal_extends_only_the_current_fenced_claim() {
        let mut intent = intent();
        let generation = intent.claim("worker-a", 100, 50).unwrap();
        let attempts = intent.attempts;
        intent.renew_claim("worker-a", generation, 120, 80).unwrap();
        assert_eq!(intent.lease_expires_at_unix_ms, Some(200));
        assert_eq!(intent.claim_generation, generation);
        assert_eq!(intent.attempts, attempts);
        assert_eq!(
            intent.renew_claim("worker-b", generation, 130, 80),
            Err(MemoryExtractionError::StaleClaim)
        );
    }

    #[test]
    fn storage_receipt_must_match_each_planned_mutation() {
        let mut intent = intent();
        let generation = intent.claim("worker-a", 100, 50).unwrap();
        intent
            .mark_extracted(
                "worker-a",
                generation,
                110,
                vec![MemoryExtractionMutation {
                    path: "/customer.md".into(),
                    content: "remember".into(),
                    observed_generation: None,
                    target_sha256: "expected".into(),
                }],
            )
            .unwrap();

        let error = intent
            .mark_stored(
                "worker-a",
                generation,
                120,
                MemoryExtractionReceipt {
                    stored_at_unix_ms: 120,
                    mutations: vec![MemoryMutationReceipt {
                        path: "/customer.md".into(),
                        target_sha256: "forged".into(),
                        already_applied: false,
                    }],
                },
            )
            .unwrap_err();
        assert_eq!(
            error,
            MemoryExtractionError::Invalid("receipt must match every proposed mutation".into())
        );
        assert_eq!(intent.status, MemoryExtractionStatus::Extracted);
        assert!(intent.receipt.is_none());
    }

    #[test]
    fn intent_is_secret_and_authorization_language_free_on_the_wire() {
        let value = serde_json::to_value(intent()).unwrap();
        let text = value.to_string();
        // Cause/effect rule: freezing a complete ordinary Agent snapshot may
        // include secret-free permission policy and credential *references*;
        // it must never persist an authorization principal or raw material.
        // `transcript[*].role` remains the Agent message role, not an IAM role.
        for forbidden in ["principal", "api_key", "bearer_token", "password", "secret"] {
            assert!(!text.contains(forbidden));
        }
        assert_eq!(value["workspace_id"], "ws-a");
        assert_eq!(value["memory_config_version"], 2);
    }

    enum CasInterference {
        FirstClaim,
        Refuse(MemoryExtractionError),
    }

    #[derive(Default)]
    struct TestRepository {
        stored: Mutex<Vec<MemoryExtractionIntent>>,
        recoverable_failures_remaining: AtomicUsize,
        recoverable_reads: AtomicUsize,
        cas_calls: AtomicUsize,
        next_cas_interference: Mutex<Option<CasInterference>>,
    }

    #[async_trait]
    impl MemoryExtractionRepository for TestRepository {
        async fn put_extraction_if_absent(
            &self,
            intent: MemoryExtractionIntent,
        ) -> Result<PutMemoryExtractionOutcome, MemoryExtractionError> {
            let mut stored = self.stored.lock().unwrap();
            match stored.iter().find(|existing| {
                existing.intent_id == intent.intent_id
                    || existing.idempotency_key == intent.idempotency_key
            }) {
                Some(existing) if existing.same_request(&intent) => {
                    Ok(PutMemoryExtractionOutcome::Existing)
                }
                Some(_) => Err(MemoryExtractionError::IdempotencyConflict(
                    intent.idempotency_key,
                )),
                None => {
                    stored.push(intent);
                    Ok(PutMemoryExtractionOutcome::Inserted)
                }
            }
        }

        async fn get_extraction(
            &self,
            intent_id: &str,
        ) -> Result<Option<MemoryExtractionIntent>, MemoryExtractionError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .find(|intent| intent.intent_id == intent_id)
                .cloned())
        }

        async fn extraction_cursor(&self, thread_id: &str) -> Result<usize, MemoryExtractionError> {
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|intent| intent.logical_thread_id() == thread_id)
                .map(MemoryExtractionIntent::transcript_cursor)
                .max()
                .unwrap_or(0))
        }

        async fn recoverable_extractions(
            &self,
            limit: usize,
        ) -> Result<Vec<MemoryExtractionIntent>, MemoryExtractionError> {
            self.recoverable_reads.fetch_add(1, Ordering::SeqCst);
            if self
                .recoverable_failures_remaining
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                    remaining.checked_sub(1)
                })
                .is_ok()
            {
                return Err(MemoryExtractionError::Storage(
                    "transient recovery read".into(),
                ));
            }
            Ok(self
                .stored
                .lock()
                .unwrap()
                .iter()
                .filter(|intent| !intent.status.is_terminal())
                .take(limit)
                .cloned()
                .collect())
        }

        async fn compare_and_swap_extraction(
            &self,
            expected_revision: u64,
            intent: MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            self.cas_calls.fetch_add(1, Ordering::SeqCst);
            let mut stored = self.stored.lock().unwrap();
            let Some(position) = stored
                .iter()
                .position(|current| current.intent_id == intent.intent_id)
            else {
                return Err(MemoryExtractionError::NotFound(intent.intent_id));
            };
            match self.next_cas_interference.lock().unwrap().take() {
                Some(CasInterference::FirstClaim) => {
                    stored[position]
                        .claim("racing-owner", 1_000, 3_000)
                        .unwrap();
                }
                Some(CasInterference::Refuse(error)) => return Err(error),
                None => {}
            }
            if stored[position].revision != expected_revision {
                return Err(MemoryExtractionError::RevisionConflict(intent.intent_id));
            }
            stored[position] = intent;
            Ok(())
        }
    }

    #[tokio::test]
    async fn controller_execution_preparation_retains_every_progressed_intent() {
        // Cause/effect matrix: C1 pristine / already selected / diagnostic /
        // claimed / retried / extracted / stored / completed / indeterminate /
        // failed; C2 default or explicit execution facts. P1 only changed facts
        // on a pristine intent use one CAS and advance its same revision. P2 an
        // unchanged choice uses no CAS. P3 every progressed/diagnostic intent
        // stays byte-exact, including its original attribution and partition.
        // No claim, auxiliary identity, mutation, receipt or extractor is reset.
        for stage in [
            "pristine",
            "selected",
            "diagnostic",
            "claimed",
            "retried",
            "extracted",
            "stored",
            "completed",
            "indeterminate",
            "failed",
        ] {
            for explicit in [false, true] {
                let repository = Arc::new(TestRepository::default());
                let controller = MemoryExtractionController::new(
                    repository.clone(),
                    "preparer",
                    awaken_time::system_clock(),
                );
                let mut original = intent();
                if stage == "selected" {
                    original = original
                        .with_execution(MemoryExtractionExecution {
                            commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                            data_subject_id: Some(awaken_runtime_contract::DataSubjectId(
                                "original-subject".into(),
                            )),
                        })
                        .unwrap();
                } else if stage == "diagnostic" {
                    original.last_error = Some("historical outcome requires observation".into());
                } else if stage != "pristine" {
                    let generation = original.claim("previous-owner", 1_000, 3_000).unwrap();
                    match stage {
                        "claimed" => {}
                        "retried" => original
                            .retry("previous-owner", generation, 1_000, "retry")
                            .unwrap(),
                        "indeterminate" => original
                            .mark_execution_indeterminate(
                                "previous-owner",
                                generation,
                                1_000,
                                "unknown",
                            )
                            .unwrap(),
                        "failed" => original
                            .terminal_fail("previous-owner", generation, 1_000, "refused")
                            .unwrap(),
                        _ => {
                            original
                                .mark_extracted("previous-owner", generation, 1_000, Vec::new())
                                .unwrap();
                            if stage != "extracted" {
                                original
                                    .mark_stored(
                                        "previous-owner",
                                        generation,
                                        1_000,
                                        MemoryExtractionReceipt {
                                            stored_at_unix_ms: 1_000,
                                            mutations: Vec::new(),
                                        },
                                    )
                                    .unwrap();
                            }
                            if stage == "completed" {
                                original
                                    .complete("previous-owner", generation, 1_000)
                                    .unwrap();
                            }
                        }
                    }
                }
                original.validate().unwrap();
                controller.enqueue(original.clone()).await.unwrap();
                let requested = if explicit {
                    MemoryExtractionExecution {
                        commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                        data_subject_id: Some(awaken_runtime_contract::DataSubjectId(
                            "next-subject".into(),
                        )),
                    }
                } else {
                    MemoryExtractionExecution::default()
                };
                let prepared = controller
                    .prepare_execution(&original.intent_id, requested.clone())
                    .await
                    .unwrap();
                let changes = stage == "pristine" && explicit;
                assert_eq!(
                    repository.cas_calls.load(Ordering::SeqCst),
                    usize::from(changes),
                    "{stage}/{explicit}"
                );
                if changes {
                    assert_eq!(prepared.execution(), &requested, "P1");
                    assert_eq!(prepared.revision, original.revision + 1, "P1");
                    let mut frame = prepared.clone();
                    frame.execution = original.execution.clone();
                    frame.revision = original.revision;
                    assert_eq!(frame, original, "P1 complete unchanged frame");
                } else {
                    assert_eq!(prepared, original, "P2/P3 {stage}/{explicit}");
                }
                assert_eq!(
                    repository
                        .get_extraction(&original.intent_id)
                        .await
                        .unwrap(),
                    Some(prepared)
                );
            }
        }
    }

    #[tokio::test]
    async fn controller_execution_preparation_observes_the_cas_winner_and_preserves_refusals() {
        // R1 first claim wins the CAS => return that exact claimed row, never
        // rewrite execution facts or retry relocation. R2 storage refuses CAS
        // => retain its original typed error and original row. R3 missing /
        // invalid stored intent => reject before CAS. The existing SQLite
        // independent-client race covers the actual shared storage fence;
        // these rows cover this controller's interpretation of each receipt.
        for cause in ["claim-wins", "storage-refuses", "missing", "invalid"] {
            let repository = Arc::new(TestRepository::default());
            let controller = MemoryExtractionController::new(
                repository.clone(),
                "preparer",
                awaken_time::system_clock(),
            );
            let mut original = intent();
            if cause == "invalid" {
                original.workspace_id.clear();
            }
            if cause != "missing" {
                repository
                    .put_extraction_if_absent(original.clone())
                    .await
                    .unwrap();
            }
            *repository.next_cas_interference.lock().unwrap() = match cause {
                "claim-wins" => Some(CasInterference::FirstClaim),
                "storage-refuses" => Some(CasInterference::Refuse(MemoryExtractionError::Storage(
                    "exact storage refusal".into(),
                ))),
                _ => None,
            };
            let result = controller
                .prepare_execution(
                    &original.intent_id,
                    MemoryExtractionExecution {
                        commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                        data_subject_id: None,
                    },
                )
                .await;
            match cause {
                "claim-wins" => {
                    let winner = result.unwrap();
                    assert_eq!(winner.status, MemoryExtractionStatus::Claimed, "R1");
                    assert_eq!(winner.claim_owner.as_deref(), Some("racing-owner"), "R1");
                    assert_eq!(
                        winner.execution(),
                        original.execution(),
                        "R1 original partition"
                    );
                    assert_eq!(
                        (winner.revision, winner.attempts, winner.claim_generation),
                        (1, 1, 1),
                        "R1"
                    );
                    assert_eq!(
                        repository
                            .get_extraction(&original.intent_id)
                            .await
                            .unwrap(),
                        Some(winner)
                    );
                }
                "storage-refuses" => assert_eq!(
                    result,
                    Err(MemoryExtractionError::Storage(
                        "exact storage refusal".into()
                    )),
                    "R2"
                ),
                "missing" => assert_eq!(
                    result,
                    Err(MemoryExtractionError::NotFound(original.intent_id.clone())),
                    "R3"
                ),
                _ => assert!(
                    matches!(result, Err(MemoryExtractionError::Invalid(_))),
                    "R3"
                ),
            }
            let writes = usize::from(matches!(cause, "claim-wins" | "storage-refuses"));
            assert_eq!(
                repository.cas_calls.load(Ordering::SeqCst),
                writes,
                "one receipt, no relocation retry"
            );
            if cause == "storage-refuses" || cause == "invalid" {
                assert_eq!(
                    repository
                        .get_extraction(&original.intent_id)
                        .await
                        .unwrap(),
                    Some(original)
                );
            }
        }
    }

    struct TestDriver {
        extraction_calls: AtomicUsize,
        first_outcome: Option<MemoryExtractionOutcome>,
        binding_valid: bool,
        validation_errors: Mutex<std::collections::VecDeque<Option<MemoryExtractionError>>>,
        application_calls: AtomicUsize,
    }

    #[async_trait]
    impl MemoryExtractionDriver for TestDriver {
        fn accepts(&self, intent: &MemoryExtractionIntent) -> bool {
            intent.session_id == "session-1"
        }

        async fn validate_binding(
            &self,
            _intent: &MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            if let Some(error) = self.validation_errors.lock().unwrap().pop_front().flatten() {
                return Err(error);
            }
            self.binding_valid
                .then_some(())
                .ok_or_else(|| MemoryExtractionError::Invalid("binding revoked".into()))
        }

        async fn extract(&self, _intent: &MemoryExtractionIntent) -> MemoryExtractionOutcome {
            let call = self.extraction_calls.fetch_add(1, Ordering::SeqCst);
            if call == 0
                && let Some(outcome) = &self.first_outcome
            {
                return outcome.clone();
            }
            MemoryExtractionOutcome::Mutations(vec![MemoryExtractionMutation {
                path: "/customer.md".into(),
                content: "remember".into(),
                observed_generation: None,
                target_sha256: "target".into(),
            }])
        }

        async fn apply(
            &self,
            _intent: &MemoryExtractionIntent,
            mutation: &MemoryExtractionMutation,
        ) -> Result<MemoryMutationReceipt, String> {
            self.application_calls.fetch_add(1, Ordering::SeqCst);
            Ok(MemoryMutationReceipt {
                path: mutation.path.clone(),
                target_sha256: mutation.target_sha256.clone(),
                already_applied: false,
            })
        }
    }

    struct ScopedDriver {
        inner: TestDriver,
        seen: Mutex<Vec<MemoryExtractionIntent>>,
    }

    #[async_trait]
    impl MemoryExtractionDriver for ScopedDriver {
        fn accepts(&self, intent: &MemoryExtractionIntent) -> bool {
            self.inner.accepts(intent)
        }

        fn extraction_commit_scope(&self) -> MemoryExtractionCommitScope {
            MemoryExtractionCommitScope::AuxiliaryThread
        }

        async fn validate_binding(
            &self,
            intent: &MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            self.inner.validate_binding(intent).await
        }

        async fn extract(&self, intent: &MemoryExtractionIntent) -> MemoryExtractionOutcome {
            self.seen.lock().unwrap().push(intent.clone());
            self.inner.extract(intent).await
        }

        async fn apply(
            &self,
            intent: &MemoryExtractionIntent,
            mutation: &MemoryExtractionMutation,
        ) -> Result<MemoryMutationReceipt, String> {
            self.inner.apply(intent, mutation).await
        }
    }

    #[tokio::test]
    async fn recovery_selects_execution_before_claim_without_relocating_prior_work() {
        // C1 pristine / already attributed / retried intent; C2 a driver that
        // executes on an auxiliary Thread. R1 pristine+C2 => existing revision
        // CAS freezes AuxiliaryThread before the first claim/extract. R2 any
        // selected or progressed C1 => original partition/attribution retained.
        // Every row keeps its stable auxiliary Run, owns a claim at extraction,
        // and completes through the original controller without content IO.
        for stage in ["pristine", "selected", "retried"] {
            let repository = Arc::new(TestRepository::default());
            let mut original = intent();
            if stage == "selected" {
                original = original
                    .with_execution(MemoryExtractionExecution {
                        commit_scope: MemoryExtractionCommitScope::Session,
                        data_subject_id: Some(awaken_runtime_contract::DataSubjectId(
                            "original".into(),
                        )),
                    })
                    .unwrap();
            } else if stage == "retried" {
                let generation = original.claim("previous", 1_000, 3_000).unwrap();
                original
                    .retry("previous", generation, 1_000, "retry")
                    .unwrap();
            }
            let expected = if stage == "pristine" {
                MemoryExtractionExecution {
                    commit_scope: MemoryExtractionCommitScope::AuxiliaryThread,
                    data_subject_id: None,
                }
            } else {
                original.execution().clone()
            };
            let controller = MemoryExtractionController::new(
                repository.clone(),
                "driver-owner",
                Arc::new(awaken_lease_testkit::ManualClock::new(1_000)),
            );
            controller.enqueue(original.clone()).await.unwrap();
            let driver = ScopedDriver {
                inner: TestDriver {
                    extraction_calls: AtomicUsize::new(0),
                    first_outcome: Some(MemoryExtractionOutcome::Mutations(Vec::new())),
                    binding_valid: true,
                    validation_errors: Mutex::new(std::collections::VecDeque::new()),
                    application_calls: AtomicUsize::new(0),
                },
                seen: Mutex::new(Vec::new()),
            };
            controller.drive_recoverable(&driver).await;
            let stored = repository
                .get_extraction(&original.intent_id)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                stored.status,
                MemoryExtractionStatus::Completed,
                "R1/R2 {stage}"
            );
            assert_eq!(stored.execution(), &expected, "R1/R2 {stage}");
            assert_eq!(
                stored.auxiliary_run_id(),
                original.auxiliary_run_id(),
                "R1/R2 {stage}"
            );
            let seen = driver.seen.lock().unwrap();
            assert_eq!(seen.len(), 1, "R1/R2 {stage}");
            assert_eq!(seen[0].execution(), &expected, "R1/R2 {stage}");
            assert_eq!(seen[0].claim_owner.as_deref(), Some("driver-owner"));
            assert!(seen[0].claim_generation > 0);
            assert_eq!(driver.inner.application_calls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn controller_owns_retry_receipt_and_completion_ordering() {
        let repository = Arc::new(TestRepository::default());
        let controller = MemoryExtractionController::new(
            repository.clone(),
            "worker-a",
            awaken_time::system_clock(),
        )
        .with_policy(MemoryExtractionPolicy {
            lease_ms: 1_000,
            heartbeat_ms: 100,
            max_attempts: 3,
            retry_base_ms: 0,
        });
        assert_eq!(
            controller.enqueue(intent()).await.unwrap(),
            PutMemoryExtractionOutcome::Inserted
        );
        assert_eq!(
            controller.enqueue(intent()).await.unwrap(),
            PutMemoryExtractionOutcome::Existing
        );
        let driver = TestDriver {
            extraction_calls: AtomicUsize::new(0),
            first_outcome: Some(MemoryExtractionOutcome::Retryable {
                reason: "temporary model failure".into(),
            }),
            binding_valid: true,
            validation_errors: Default::default(),
            application_calls: AtomicUsize::new(0),
        };

        controller.drive_recoverable(&driver).await;

        let completed = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, MemoryExtractionStatus::Completed);
        assert_eq!(completed.attempts, 2);
        assert_eq!(completed.receipt.unwrap().mutations.len(), 1);
        assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn completed_extraction_receipt_uses_the_controller_clock() {
        // Causes: C1 one recoverable intent and a successful bound driver;
        // C2 the injected clock reads 1_234, independent of the host clock.
        // Effects: E1 exactly one extraction completes, E2 its durable receipt
        // records 1_234, E3 the completed claim is released. Decision rule:
        // R1 C1+C2 -> E1/E2/E3; the real host clock cannot stamp the receipt.
        let repository = Arc::new(TestRepository::default());
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_234));
        let controller = MemoryExtractionController::new(repository.clone(), "worker-a", clock);
        controller.enqueue(intent()).await.unwrap();
        let driver = TestDriver {
            extraction_calls: AtomicUsize::new(0),
            first_outcome: None,
            binding_valid: true,
            validation_errors: Default::default(),
            application_calls: AtomicUsize::new(0),
        };

        controller.drive_recoverable(&driver).await;

        let completed = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, MemoryExtractionStatus::Completed, "E1");
        assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 1, "E1");
        assert_eq!(
            completed.receipt.as_ref().unwrap().stored_at_unix_ms,
            1_234,
            "E2"
        );
        assert!(completed.claim_owner.is_none(), "E3");
    }

    #[tokio::test]
    async fn recovery_scan_is_exhaustive_and_survives_one_transient_read_error() {
        // Cause/effect graph: C1 the accepted binding is inside/beyond the first
        // 64 global rows; C2 a recoverable repository read succeeds/fails once;
        // C3 all earlier rows belong to other physical Sessions. Effects: E1 the
        // matching intent is eventually claimed and completed; E2 foreign rows
        // remain untouched; E3 the existing controller stays alive after one
        // transient read error. Constraints: K1 repository ordering and the
        // global port remain unchanged; K2 `driver.accepts` is the sole frozen-
        // binding predicate; K3 no second reconciler, timer, or identity exists.
        //
        // | Rule | accepted position | first read | earlier rows | Effects |
        // | R1   | <=64              | success    | foreign      | E1,E2   |
        // | R2   | 65                | success    | foreign      | E1,E2   |
        // | R3   | 65                | transient  | foreign      | E1,E2,E3|
        //
        // R1 is covered by `controller_owns_retry_receipt_and_completion_ordering`;
        // this test composes R2+R3, the starvation/crash-retry boundary.
        let repository = Arc::new(TestRepository {
            recoverable_failures_remaining: AtomicUsize::new(1),
            ..TestRepository::default()
        });
        let controller = MemoryExtractionController::new(
            repository.clone(),
            "worker-a",
            awaken_time::system_clock(),
        )
        .with_policy(MemoryExtractionPolicy {
            lease_ms: 1_000,
            heartbeat_ms: 100,
            max_attempts: 3,
            retry_base_ms: 0,
        });
        for index in 0..64 {
            let mut foreign = intent();
            foreign.intent_id = format!("foreign-{index:02}");
            foreign.idempotency_key = format!("foreign-terminal-{index:02}");
            foreign.session_id = format!("foreign-session-{index:02}");
            controller.enqueue(foreign).await.unwrap();
        }
        controller.enqueue(intent()).await.unwrap();
        let driver = TestDriver {
            extraction_calls: AtomicUsize::new(0),
            first_outcome: None,
            binding_valid: true,
            validation_errors: Default::default(),
            application_calls: AtomicUsize::new(0),
        };

        controller.drive_recoverable(&driver).await;

        let completed = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, MemoryExtractionStatus::Completed, "R3/E1");
        assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 1, "R3/E1");
        assert!(
            repository.recoverable_reads.load(Ordering::SeqCst) >= 3,
            "R3/E3 retries once and proves global exhaustion beyond 64"
        );
        assert_eq!(
            repository
                .get_extraction("foreign-00")
                .await
                .unwrap()
                .unwrap()
                .status,
            MemoryExtractionStatus::Pending,
            "R3/E2"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn lease_wait_observes_a_terminal_winner_without_reclaiming_live_work() {
        // Cause/effect table for the original LeaseHeld wait, default L=3_000:
        // C1 same/other controller owner; C2 another owner completes a valid
        // empty extraction while this driver waits; C3 heartbeat H=1_000/0.
        // R1 live lease -> Pending, original row/CAS/attempt/effects unchanged.
        // R2 C2 -> reobserve the terminal winner within max(H,1), before L,
        // with no extraction/application/CAS by the waiter, even for C1=same.
        // R3 H=0 -> positive existing wake floor, never a zero-sleep spin.
        // R4 !C2 -> still fenced at L-1; after L+1 the original claim law
        // permits generation+1 and exactly one extraction/application.
        // The external winner uses canonical aggregate transitions and the
        // existing repository CAS; this case tests the waiting controller,
        // not the winner's transaction (the original PG participant owns it).
        // Removing only the heartbeat cap leaves R2 asleep until L+1, so the
        // explicit paused-time poll fails instead of auto-advancing to expiry.
        use std::future::{Future as _, poll_fn};
        use std::task::Poll;

        for (owner, heartbeat_ms, finishes) in [
            ("worker-a", 1_000, true),
            ("worker-b", 1_000, true),
            ("worker-b", 0, true),
            ("worker-b", 1_000, false),
        ] {
            let repository = Arc::new(TestRepository::default());
            let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
            let policy = MemoryExtractionPolicy {
                heartbeat_ms,
                ..MemoryExtractionPolicy::default()
            };
            let mut claimed = intent();
            let generation = claimed
                .claim("worker-a", clock.now_ms(), policy.lease_ms)
                .unwrap();
            let expires = claimed.lease_expires_at_unix_ms.unwrap();
            let controller =
                MemoryExtractionController::new(repository.clone(), owner, clock.clone())
                    .with_policy(policy);
            controller.enqueue(claimed.clone()).await.unwrap();
            let driver = TestDriver {
                extraction_calls: AtomicUsize::new(0),
                first_outcome: None,
                binding_valid: true,
                validation_errors: Default::default(),
                application_calls: AtomicUsize::new(0),
            };
            let mut waiting = std::pin::pin!(controller.drive_recoverable(&driver));
            assert!(
                poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx)))
                    .await
                    .is_pending(),
                "R1"
            );
            assert_eq!(
                repository.get_extraction("extract-1").await.unwrap(),
                Some(claimed.clone()),
                "R1"
            );
            assert_eq!(repository.cas_calls.load(Ordering::SeqCst), 0, "R1");
            assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 0, "R1");
            assert_eq!(driver.application_calls.load(Ordering::SeqCst), 0, "R1");

            let completed = if finishes {
                let mut winner = claimed.clone();
                winner
                    .mark_extracted("worker-a", generation, clock.now_ms(), Vec::new())
                    .unwrap();
                winner
                    .mark_stored(
                        "worker-a",
                        generation,
                        clock.now_ms(),
                        MemoryExtractionReceipt {
                            stored_at_unix_ms: clock.now_ms(),
                            mutations: Vec::new(),
                        },
                    )
                    .unwrap();
                winner
                    .complete("worker-a", generation, clock.now_ms())
                    .unwrap();
                winner.validate().unwrap();
                repository
                    .compare_and_swap_extraction(claimed.revision, winner.clone())
                    .await
                    .unwrap();
                Some(winner)
            } else {
                None
            };
            let cadence = heartbeat_ms.max(1);
            clock.advance(cadence);
            tokio::time::advance(std::time::Duration::from_millis(cadence)).await;
            tokio::task::yield_now().await;
            let observed = poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx))).await;
            if let Some(completed) = completed {
                assert!(
                    observed.is_ready(),
                    "R2/R3 owner={owner} heartbeat={heartbeat_ms}"
                );
                assert_eq!(
                    repository.get_extraction("extract-1").await.unwrap(),
                    Some(completed),
                    "R2 exact terminal winner"
                );
                assert_eq!(
                    repository.cas_calls.load(Ordering::SeqCst),
                    1,
                    "R2 only the winner CAS"
                );
                assert_eq!(
                    driver.extraction_calls.load(Ordering::SeqCst),
                    0,
                    "R2 no second extraction"
                );
                assert_eq!(
                    driver.application_calls.load(Ordering::SeqCst),
                    0,
                    "R2 no second application"
                );
            } else {
                assert!(observed.is_pending(), "R4 still live at heartbeat");
                assert_eq!(
                    repository.get_extraction("extract-1").await.unwrap(),
                    Some(claimed.clone()),
                    "R4 no early claim"
                );
                let until_before_expiry = expires - clock.now_ms() - 1;
                clock.advance(until_before_expiry);
                tokio::time::advance(std::time::Duration::from_millis(until_before_expiry)).await;
                tokio::task::yield_now().await;
                assert!(
                    poll_fn(|cx| Poll::Ready(waiting.as_mut().poll(cx)))
                        .await
                        .is_pending(),
                    "R4 expiry-1"
                );
                assert_eq!(
                    repository.get_extraction("extract-1").await.unwrap(),
                    Some(claimed),
                    "R4 exact live claim retained"
                );
                assert_eq!(repository.cas_calls.load(Ordering::SeqCst), 0, "R4");
                assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 0, "R4");
                assert_eq!(driver.application_calls.load(Ordering::SeqCst), 0, "R4");
                clock.advance(2);
                tokio::time::advance(std::time::Duration::from_millis(2)).await;
                waiting.await;
                let recovered = repository
                    .get_extraction("extract-1")
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    recovered.status,
                    MemoryExtractionStatus::Completed,
                    "R4 expiry+1"
                );
                assert_eq!(
                    recovered.claim_generation,
                    generation + 1,
                    "R4 original epoch fence"
                );
                assert_eq!(recovered.attempts, 2, "R4 one new attempt");
                assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 1, "R4");
                assert_eq!(driver.application_calls.load(Ordering::SeqCst), 1, "R4");
            }
        }
    }

    #[tokio::test]
    async fn heartbeat_renews_from_the_latest_claim_revision() {
        // Concurrent claim-revision graph: C1 the controller owns generation G;
        // C2 credential materialization commits a newer revision while inference
        // is running; C3 the injected clock advances from 1_000 to 2_000 while
        // the claim remains live, then reaches its new expiry at 12_000.
        // Effects: E1 preserve the receipt, E2 renew the same G lease to
        // 12_000, E3 do not consume a retry attempt, E4 reject renewal at the
        // exclusive expiry without persisting a changed claim. Decision rules:
        // R1 C1+C2+C3@2_000 -> E1/E2/E3; R2 C1+C3@12_000 -> E4.
        let repository = Arc::new(TestRepository::default());
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let controller =
            MemoryExtractionController::new(repository.clone(), "worker-a", clock.clone())
                .with_policy(MemoryExtractionPolicy {
                    lease_ms: 10_000,
                    heartbeat_ms: 100,
                    max_attempts: 3,
                    retry_base_ms: 0,
                });
        controller.enqueue(intent()).await.unwrap();
        let mut claimed = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        let expected_revision = claimed.revision;
        let generation = claimed.claim("worker-a", clock.now_ms(), 10_000).unwrap();
        repository
            .compare_and_swap_extraction(expected_revision, claimed.clone())
            .await
            .unwrap();

        let mut with_receipt = claimed.clone();
        let expected_revision = with_receipt.revision;
        with_receipt
            .record_credential_realization(
                "worker-a",
                generation,
                clock.now_ms(),
                credential_receipt(generation),
            )
            .unwrap();
        repository
            .compare_and_swap_extraction(expected_revision, with_receipt.clone())
            .await
            .unwrap();

        clock.set(2_000);
        controller
            .renew_current_claim(&mut claimed, generation)
            .await
            .expect("R1 renews current state");
        assert_eq!(claimed.claim_generation, generation, "E2");
        assert_eq!(claimed.lease_expires_at_unix_ms, Some(12_000), "E2");
        assert_eq!(claimed.attempts, 1, "E3");
        assert_eq!(claimed.credential_realizations.len(), 1, "E1");
        clock.set(12_000);
        assert!(
            controller
                .renew_current_claim(&mut claimed, generation)
                .await
                .is_err(),
            "R2/E4"
        );
        assert_eq!(claimed.lease_expires_at_unix_ms, Some(12_000), "E4");
        let persisted = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(persisted.credential_realizations.len(), 1, "E1 durable");
        assert_eq!(
            persisted.lease_expires_at_unix_ms,
            Some(12_000),
            "E4 durable"
        );
    }

    /// One shared connection, as the embedded SQLite store has: every
    /// repository call holds it, and an acquire waits at most the store's
    /// admission budget before failing.
    struct OneConnectionRepository {
        inner: TestRepository,
        connection: Arc<tokio::sync::Mutex<()>>,
    }

    impl OneConnectionRepository {
        async fn connect(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, MemoryExtractionError> {
            tokio::time::timeout(std::time::Duration::from_secs(10), self.connection.lock())
                .await
                .map_err(|_| {
                    MemoryExtractionError::Storage("connection admission timed out".into())
                })
        }
    }

    #[async_trait]
    impl MemoryExtractionRepository for OneConnectionRepository {
        async fn put_extraction_if_absent(
            &self,
            intent: MemoryExtractionIntent,
        ) -> Result<PutMemoryExtractionOutcome, MemoryExtractionError> {
            let _connection = self.connect().await?;
            self.inner.put_extraction_if_absent(intent).await
        }

        async fn get_extraction(
            &self,
            intent_id: &str,
        ) -> Result<Option<MemoryExtractionIntent>, MemoryExtractionError> {
            let _connection = self.connect().await?;
            self.inner.get_extraction(intent_id).await
        }

        async fn extraction_cursor(&self, thread_id: &str) -> Result<usize, MemoryExtractionError> {
            let _connection = self.connect().await?;
            self.inner.extraction_cursor(thread_id).await
        }

        async fn recoverable_extractions(
            &self,
            limit: usize,
        ) -> Result<Vec<MemoryExtractionIntent>, MemoryExtractionError> {
            let _connection = self.connect().await?;
            self.inner.recoverable_extractions(limit).await
        }

        async fn compare_and_swap_extraction(
            &self,
            expected_revision: u64,
            intent: MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            let _connection = self.connect().await?;
            self.inner
                .compare_and_swap_extraction(expected_revision, intent)
                .await
        }
    }

    /// An extractor that is mid-read of the same store, holding its one
    /// connection, when the claim heartbeat comes due.
    struct ConnectionHoldingDriver {
        inner: TestDriver,
        connection: Arc<tokio::sync::Mutex<()>>,
        hold: std::time::Duration,
    }

    #[async_trait]
    impl MemoryExtractionDriver for ConnectionHoldingDriver {
        fn accepts(&self, intent: &MemoryExtractionIntent) -> bool {
            self.inner.accepts(intent)
        }

        async fn validate_binding(
            &self,
            intent: &MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            self.inner.validate_binding(intent).await
        }

        async fn extract(&self, intent: &MemoryExtractionIntent) -> MemoryExtractionOutcome {
            let connection = self.connection.lock().await;
            tokio::time::sleep(self.hold).await;
            drop(connection);
            self.inner.extract(intent).await
        }

        async fn apply(
            &self,
            intent: &MemoryExtractionIntent,
            mutation: &MemoryExtractionMutation,
        ) -> Result<MemoryMutationReceipt, String> {
            self.inner.apply(intent, mutation).await
        }
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_renews_beside_an_extractor_that_holds_the_store_connection() {
        // Decision table on a one-connection store, heartbeat H = 100ms:
        // C1 the extractor holds the connection from 0 to 3H (a read in flight);
        // C2 the heartbeat comes due at H, while C1 still holds it.
        // E1 the renewal waits for the connection while the extractor keeps
        //    running, so the first attempt completes with its receipt.
        // E2 no renewal fails on connection admission: no retry is spent and
        //    the extractor runs once.
        // A heartbeat renewed in place of the extractor parks it at H; the
        // renewal then waits out the 10s admission budget for the connection
        // only the parked extractor can release, fails, and spends a retry.
        // Paused time makes that interleaving exact rather than load-dependent.
        let connection = Arc::new(tokio::sync::Mutex::new(()));
        let repository = Arc::new(OneConnectionRepository {
            inner: TestRepository::default(),
            connection: connection.clone(),
        });
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let controller = MemoryExtractionController::new(repository.clone(), "worker-a", clock)
            .with_policy(MemoryExtractionPolicy {
                lease_ms: 60_000,
                heartbeat_ms: 100,
                max_attempts: 3,
                retry_base_ms: 0,
            });
        controller.enqueue(intent()).await.unwrap();
        let driver = ConnectionHoldingDriver {
            inner: TestDriver {
                extraction_calls: AtomicUsize::new(0),
                first_outcome: None,
                binding_valid: true,
                validation_errors: Default::default(),
                application_calls: AtomicUsize::new(0),
            },
            connection,
            hold: std::time::Duration::from_millis(300),
        };

        controller.drive_recoverable(&driver).await;

        let completed = repository
            .inner
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, MemoryExtractionStatus::Completed, "E1");
        assert!(completed.receipt.is_some(), "E1");
        assert_eq!(completed.attempts, 1, "E2 no retry spent");
        assert_eq!(
            driver.inner.extraction_calls.load(Ordering::SeqCst),
            1,
            "E2 extractor ran once"
        );
    }

    /// An extractor that recalls through a real memory directory before it
    /// proposes, the way an extractor reads the store it writes to.
    #[cfg(unix)]
    struct DirectoryRecallingDriver {
        inner: TestDriver,
        store: crate::localfs::MemoryDir,
        reading: Arc<tokio::sync::Notify>,
        recalled: Mutex<Vec<String>>,
    }

    #[cfg(unix)]
    #[async_trait]
    impl MemoryExtractionDriver for DirectoryRecallingDriver {
        fn accepts(&self, intent: &MemoryExtractionIntent) -> bool {
            self.inner.accepts(intent)
        }

        async fn validate_binding(
            &self,
            intent: &MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            self.inner.validate_binding(intent).await
        }

        async fn extract(&self, intent: &MemoryExtractionIntent) -> MemoryExtractionOutcome {
            self.reading.notify_one();
            let entries = crate::localfs::MemoryStoreHandle::entries(&self.store)
                .await
                .expect("directory recall");
            self.recalled
                .lock()
                .unwrap()
                .extend(entries.into_iter().map(|entry| entry.content));
            self.inner.extract(intent).await
        }

        async fn apply(
            &self,
            intent: &MemoryExtractionIntent,
            mutation: &MemoryExtractionMutation,
        ) -> Result<MemoryMutationReceipt, String> {
            self.inner.apply(intent, mutation).await
        }
    }

    #[cfg(unix)]
    #[tokio::test(start_paused = true)]
    async fn claim_stays_live_while_the_extractor_file_read_is_parked_past_the_lease() {
        // Decision table, lease L = 3 heartbeats H:
        // C1 the extractor's directory read blocks in the kernel (the memory
        //    file is a FIFO with no writer yet), as fsync pressure stalls IO;
        // C2 claim time and the heartbeat cadence move on by 2L, one H at a
        //    time, while that read stays parked.
        // E1 the heartbeat renews on every H, so after 2L the claim is still
        //    held and expires beyond the original lease;
        // E2 once the read is released the first attempt completes with its
        //    receipt and the parked content: no retry, one extraction.
        // A read on the async worker parks the whole runtime instead: nothing
        // renews, nothing can release it, and only the writer's bounded wait
        // below ends the read, after which E1 is observed on a finished claim.
        let root = tempfile::tempdir().unwrap();
        let held = root.path().join("held.md");
        let status = std::process::Command::new("mkfifo")
            .arg(&held)
            .status()
            .expect("mkfifo");
        assert!(status.success(), "mkfifo {}", held.display());
        let repository = Arc::new(TestRepository::default());
        let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
        let controller =
            MemoryExtractionController::new(repository.clone(), "worker-a", clock.clone())
                .with_policy(MemoryExtractionPolicy {
                    lease_ms: 3_000,
                    heartbeat_ms: 1_000,
                    max_attempts: 3,
                    retry_base_ms: 0,
                });
        controller.enqueue(intent()).await.unwrap();
        let reading = Arc::new(tokio::sync::Notify::new());
        let driver = DirectoryRecallingDriver {
            inner: TestDriver {
                extraction_calls: AtomicUsize::new(0),
                first_outcome: None,
                binding_valid: true,
                validation_errors: Default::default(),
                application_calls: AtomicUsize::new(0),
            },
            store: crate::localfs::MemoryDir::open(root.path()).unwrap(),
            reading: reading.clone(),
            recalled: Mutex::default(),
        };
        let (release, released) = std::sync::mpsc::channel::<()>();
        let writer = std::thread::spawn(move || {
            // Bounded only so a read that parks the async worker fails this test instead of hanging it
            let _ = released.recv_timeout(std::time::Duration::from_secs(5));
            std::fs::write(&held, "parked read released").unwrap();
        });
        let observe = async {
            reading.notified().await;
            let parked_at = clock.now_ms();
            for _ in 0..6 {
                clock.advance(1_000);
                tokio::time::advance(std::time::Duration::from_millis(1_000)).await;
            }
            let during = repository
                .get_extraction("extract-1")
                .await
                .unwrap()
                .unwrap();
            let _ = release.send(());
            (parked_at, during)
        };

        let ((), (parked_at, during)) =
            tokio::join!(controller.drive_recoverable(&driver), observe);
        writer.join().unwrap();

        assert_eq!(during.status, MemoryExtractionStatus::Claimed, "E1");
        let expires = during.lease_expires_at_unix_ms.expect("E1 a held claim");
        assert!(
            expires > clock.now_ms() && expires > parked_at + 3_000,
            "E1 renewed past the original lease: expires {expires}, now {}",
            clock.now_ms()
        );
        let completed = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.status, MemoryExtractionStatus::Completed, "E2");
        assert!(completed.receipt.is_some(), "E2");
        assert_eq!(completed.attempts, 1, "E2 no retry spent");
        assert_eq!(
            driver.inner.extraction_calls.load(Ordering::SeqCst),
            1,
            "E2 extractor ran once"
        );
        assert_eq!(
            *driver.recalled.lock().unwrap(),
            ["parked read released"],
            "E2"
        );
    }

    #[tokio::test]
    async fn revoked_binding_fails_terminally_without_running_extractor() {
        let repository = Arc::new(TestRepository::default());
        let controller = MemoryExtractionController::new(
            repository.clone(),
            "worker-a",
            awaken_time::system_clock(),
        );
        controller.enqueue(intent()).await.unwrap();
        let driver = TestDriver {
            extraction_calls: AtomicUsize::new(0),
            first_outcome: None,
            binding_valid: false,
            validation_errors: Default::default(),
            application_calls: AtomicUsize::new(0),
        };

        controller.drive_recoverable(&driver).await;

        let failed = repository
            .get_extraction("extract-1")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(failed.status, MemoryExtractionStatus::TerminalFailed);
        assert_eq!(failed.last_error.as_deref(), Some("binding revoked"));
        assert_eq!(driver.extraction_calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn binding_dependency_failures_retry_the_same_extraction_stage() {
        // Cause/effect graph: C1 validation before model / after committed
        // proposals / recovered proposals / stored receipt; C2 unavailable/storage/invalid;
        // C3 one or three remaining attempts. D1 transient+budget => complete
        // the same intent and auxiliary Run; D2 invalid or exhausted => terminal
        // without content IO. D3 after-extract/recovery retains proposals and
        // never runs the extractor again; D4 a stored receipt is completed
        // without reapplying content. No stage is reset to obtain a retry.
        for stage in [
            "before-model",
            "after-proposals",
            "recovered-proposals",
            "stored-receipt",
        ] {
            for class in ["unavailable", "storage", "invalid"] {
                for budget in [1, 3] {
                    let repository = Arc::new(TestRepository::default());
                    let clock = Arc::new(awaken_lease_testkit::ManualClock::new(1_000));
                    let mut initial = intent();
                    if matches!(stage, "recovered-proposals" | "stored-receipt") {
                        let generation = initial.claim("previous", 1_000, 3_000).unwrap();
                        initial
                            .mark_extracted(
                                "previous",
                                generation,
                                1_000,
                                vec![MemoryExtractionMutation {
                                    path: "/customer.md".into(),
                                    content: "remember".into(),
                                    observed_generation: None,
                                    target_sha256: "target".into(),
                                }],
                            )
                            .unwrap();
                        if stage == "stored-receipt" {
                            initial
                                .mark_stored(
                                    "previous",
                                    generation,
                                    1_000,
                                    MemoryExtractionReceipt {
                                        stored_at_unix_ms: 1_000,
                                        mutations: vec![MemoryMutationReceipt {
                                            path: "/customer.md".into(),
                                            target_sha256: "target".into(),
                                            already_applied: false,
                                        }],
                                    },
                                )
                                .unwrap();
                        }
                        initial
                            .retry("previous", generation, 1_000, "restart")
                            .unwrap();
                    }
                    let previous_attempts = initial.attempts;
                    let run = initial.auxiliary_run_id();
                    let controller =
                        MemoryExtractionController::new(repository.clone(), "worker", clock)
                            .with_policy(MemoryExtractionPolicy {
                                lease_ms: 3_000,
                                heartbeat_ms: 1_000,
                                max_attempts: previous_attempts + budget,
                                retry_base_ms: 0,
                            });
                    controller.enqueue(initial).await.unwrap();
                    let error = match class {
                        "unavailable" => {
                            MemoryExtractionError::Unavailable("observation failed".into())
                        }
                        "storage" => MemoryExtractionError::Storage("observation failed".into()),
                        _ => MemoryExtractionError::Invalid("binding revoked".into()),
                    };
                    let mut validation_errors = std::collections::VecDeque::new();
                    if stage == "after-proposals" {
                        validation_errors.push_back(None);
                    }
                    validation_errors.push_back(Some(error));
                    let driver = TestDriver {
                        extraction_calls: AtomicUsize::new(0),
                        first_outcome: None,
                        binding_valid: true,
                        validation_errors: Mutex::new(validation_errors),
                        application_calls: AtomicUsize::new(0),
                    };
                    controller.drive_recoverable(&driver).await;
                    let stored = repository
                        .get_extraction("extract-1")
                        .await
                        .unwrap()
                        .unwrap();
                    let completes = class != "invalid" && budget > 1;
                    assert_eq!(
                        stored.status,
                        if completes {
                            MemoryExtractionStatus::Completed
                        } else {
                            MemoryExtractionStatus::TerminalFailed
                        },
                        "{stage}/{class}/{budget}"
                    );
                    assert_eq!(stored.auxiliary_run_id(), run, "D1 same Run");
                    assert_eq!(
                        stored.attempts,
                        previous_attempts + if completes { 2 } else { 1 },
                        "D1/D2 bounded retry"
                    );
                    assert_eq!(
                        driver.application_calls.load(Ordering::SeqCst),
                        usize::from(completes && stage != "stored-receipt"),
                        "D2 content effects"
                    );
                    let extracts =
                        stage == "after-proposals" || (stage == "before-model" && completes);
                    assert_eq!(
                        driver.extraction_calls.load(Ordering::SeqCst),
                        usize::from(extracts),
                        "D3 no proposal re-execution"
                    );
                    if stage != "before-model" {
                        assert_eq!(stored.mutations.len(), 1, "D3 retained proposals");
                    }
                    if stage == "stored-receipt" {
                        assert!(stored.receipt.is_some(), "D4 receipt retained");
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn controller_never_retries_indeterminate_or_permanent_extraction() {
        // Cause/effect graph: C1 extraction result is retryable, execution-
        // indeterminate, or permanent; C2 the retry budget remains. Effects: E1
        // retryable may reclaim the same intent; E2 unknown becomes the explicit
        // attention terminal and keeps the stable Run id; E3 permanent becomes
        // TerminalFailed; E4 neither E2 nor E3 invokes the extractor twice.
        // | Rule | result          | budget | terminal                 | calls |
        // | R1   | Retryable       | yes    | eventual Completed       | 2     |
        // | R2   | Indeterminate   | yes    | ExecutionIndeterminate   | 1     |
        // | R3   | Permanent       | yes    | TerminalFailed           | 1     |
        // | R4   | Unknown/wrong id| yes    | TerminalFailed           | 1     |
        // R1 is owned by controller_owns_retry_receipt_and_completion_ordering;
        // this test covers R2-R4 and the no-blind-replay/identity invariant.
        for (suffix, outcome, expected, expected_error) in [
            (
                "unknown",
                MemoryExtractionOutcome::ExecutionIndeterminate {
                    auxiliary_run_id: "extract-1/agent/run".into(),
                    reason: "provider result unknown".into(),
                },
                MemoryExtractionStatus::ExecutionIndeterminate,
                "provider result unknown",
            ),
            (
                "permanent",
                MemoryExtractionOutcome::PermanentFailure {
                    reason: "stable Run failed".into(),
                },
                MemoryExtractionStatus::TerminalFailed,
                "stable Run failed",
            ),
            (
                "foreign-unknown",
                MemoryExtractionOutcome::ExecutionIndeterminate {
                    auxiliary_run_id: "another-intent/agent/run".into(),
                    reason: "provider result unknown".into(),
                },
                MemoryExtractionStatus::TerminalFailed,
                "foreign auxiliary Run",
            ),
        ] {
            let repository = Arc::new(TestRepository::default());
            let controller = MemoryExtractionController::new(
                repository.clone(),
                "worker-a",
                awaken_time::system_clock(),
            )
            .with_policy(MemoryExtractionPolicy {
                lease_ms: 1_000,
                heartbeat_ms: 100,
                max_attempts: 3,
                retry_base_ms: 0,
            });
            controller.enqueue(intent()).await.unwrap();
            let driver = TestDriver {
                extraction_calls: AtomicUsize::new(0),
                first_outcome: Some(outcome),
                binding_valid: true,
                validation_errors: Default::default(),
                application_calls: AtomicUsize::new(0),
            };

            controller.drive_recoverable(&driver).await;

            let terminal = repository
                .get_extraction("extract-1")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(terminal.status, expected, "{suffix}: R2-R4 terminal");
            assert_eq!(
                driver.extraction_calls.load(Ordering::SeqCst),
                1,
                "{suffix}: R2-R4/E4"
            );
            assert_eq!(terminal.auxiliary_run_id(), "extract-1/agent/run");
            assert!(
                terminal
                    .last_error
                    .as_deref()
                    .is_some_and(|error| error.contains(expected_error)),
                "{suffix}: exact terminal diagnostic"
            );
        }
    }

    #[tokio::test]
    async fn terminal_enqueue_uses_a_durable_snapshot_window_and_stable_agent_identity() {
        let repository = Arc::new(TestRepository::default());
        let controller = MemoryExtractionController::new(
            repository.clone(),
            "worker-a",
            awaken_time::system_clock(),
        );
        let first = Message::text(Id("m1".into()), Role::User, "first new fact");
        let recall = Message::text(
            Id(format!("{}-1", crate::RECALL_MESSAGE_ID_PREFIX)),
            Role::System,
            "request-only recall must not be re-extracted",
        );
        let second = Message::text(Id("m2".into()), Role::User, "second new fact");
        let request = |run: &str, transcript: Vec<Message>| MemoryTerminalExtractionRequest {
            workspace_id: "ws-a".into(),
            session_id: "session-1".into(),
            terminal_run_id: run.into(),
            memory_store_id: "memory-1".into(),
            memory_config_version: 2,
            committed_transcript: TranscriptSnapshot::new(
                awaken_agent_contract::agent::thread::Id("session-1".into()),
                awaken_agent_contract::thread::read::transcript::TranscriptView::RawCommitted,
                transcript,
            ),
            extractor: intent().extractor,
            execution: MemoryExtractionExecution::default(),
        };

        controller
            .enqueue_terminal(request("run-1", vec![first.clone(), recall.clone()]))
            .await
            .unwrap();
        controller
            .enqueue_terminal(request(
                "run-2",
                vec![first.clone(), recall.clone(), second.clone()],
            ))
            .await
            .unwrap();
        assert_eq!(
            controller
                .enqueue_terminal(request("run-2", vec![first, recall, second.clone()]))
                .await
                .unwrap(),
            PutMemoryExtractionOutcome::Existing
        );

        let first_intent = repository
            .get_extraction("memory-extraction:session-1:run-1")
            .await
            .unwrap()
            .unwrap();
        let second_intent = repository
            .get_extraction("memory-extraction:session-1:run-2")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (first_intent.transcript_start, first_intent.transcript_end),
            (0, 2)
        );
        assert_eq!(
            first_intent.transcript,
            vec![Message::text(Id("m1".into()), Role::User, "first new fact")]
        );
        assert_eq!(
            first_intent.transcript_ranges,
            vec![TranscriptRange::new(0, 1)]
        );
        assert_eq!(
            first_intent
                .transcript_snapshot
                .as_ref()
                .expect("snapshot")
                .end_seq,
            2
        );
        assert_eq!(
            first_intent.auxiliary_thread_id(),
            "memory-extraction:session-1:run-1/agent"
        );
        assert_eq!(
            first_intent.auxiliary_run_id(),
            "memory-extraction:session-1:run-1/agent/run"
        );
        assert_eq!(
            (second_intent.transcript_start, second_intent.transcript_end),
            (2, 3)
        );
        assert_eq!(
            second_intent.transcript_ranges,
            vec![TranscriptRange::new(2, 3)]
        );
        assert_eq!(second_intent.transcript, vec![second]);
        assert_eq!(repository.extraction_cursor("session-1").await.unwrap(), 3);
    }

    #[tokio::test]
    async fn terminal_enqueue_separates_physical_session_from_logical_thread_identity() {
        // Cause/effect graph: C1 physical Session equals/differs from the logical
        // Thread; C2 an earlier intent belongs to the same/a sibling logical
        // Thread; C3 delivery is exact or reuses the stable logical identity with
        // a different physical Session; C4 a legacy range intent has no snapshot.
        // Effects: E1 persist the physical Session for recovery ownership; E2
        // derive idempotency and cursor from the logical snapshot Thread; E3 keep
        // sibling cursors independent; E4 exact redelivery is Existing while a
        // changed physical owner conflicts; E5 legacy logical identity falls back
        // to its Session. Constraints: one intent stores no second logical id;
        // `TranscriptSnapshotRef.thread_id` remains the only snapshot-backed
        // logical authority, and pending intents already advance the cursor.
        //
        // | Rule | C1       | C2          | C3               | C4 | effects   |
        // | R1   | distinct | same        | fresh            | F  | E1,E2    |
        // | R2   | distinct | sibling     | fresh            | F  | E1,E2,E3 |
        // | R3   | distinct | same        | exact/different  | F  | E4       |
        // | R4   | equal    | none        | fresh            | T  | E5       |
        let repository = Arc::new(TestRepository::default());
        let controller = MemoryExtractionController::new(
            repository.clone(),
            "worker-a",
            awaken_time::system_clock(),
        );
        let request = |session: &str, thread: &str, run: &str, transcript: Vec<Message>| {
            MemoryTerminalExtractionRequest {
                workspace_id: "ws-a".into(),
                session_id: session.into(),
                terminal_run_id: run.into(),
                memory_store_id: "memory-1".into(),
                memory_config_version: 2,
                committed_transcript: TranscriptSnapshot::new(
                    awaken_agent_contract::agent::thread::Id(thread.into()),
                    awaken_agent_contract::thread::read::transcript::TranscriptView::RawCommitted,
                    transcript,
                ),
                extractor: intent().extractor,
                execution: MemoryExtractionExecution::default(),
            }
        };
        let child_a_first = Message::text(Id("a1".into()), Role::User, "first child A fact");
        let child_a_second = Message::text(Id("a2".into()), Role::User, "second child A fact");
        let child_b_first = Message::text(Id("b1".into()), Role::User, "first child B fact");

        controller
            .enqueue_terminal(request(
                "parent-session",
                "child-a",
                "run-1",
                vec![child_a_first.clone()],
            ))
            .await
            .expect("R1 child A first terminal");
        controller
            .enqueue_terminal(request(
                "parent-session",
                "child-a",
                "run-2",
                vec![child_a_first.clone(), child_a_second.clone()],
            ))
            .await
            .expect("R1 child A second terminal");
        controller
            .enqueue_terminal(request(
                "parent-session",
                "child-b",
                "run-1",
                vec![child_b_first.clone()],
            ))
            .await
            .expect("R2 sibling child terminal");

        let child_a = repository
            .get_extraction("memory-extraction:child-a:run-2")
            .await
            .unwrap()
            .expect("R1 child A intent");
        let child_b = repository
            .get_extraction("memory-extraction:child-b:run-1")
            .await
            .unwrap()
            .expect("R2 child B intent");
        assert_eq!(child_a.session_id, "parent-session", "R1/E1");
        assert_eq!(child_a.logical_thread_id(), "child-a", "R1/E2");
        assert_eq!(child_a.transcript, vec![child_a_second], "R1/E2");
        assert_eq!((child_a.transcript_start, child_a.transcript_end), (1, 2));
        assert_eq!(child_b.session_id, "parent-session", "R2/E1");
        assert_eq!(child_b.logical_thread_id(), "child-b", "R2/E2");
        assert_eq!(child_b.transcript, vec![child_b_first], "R2/E3");
        assert_eq!((child_b.transcript_start, child_b.transcript_end), (0, 1));
        assert_eq!(repository.extraction_cursor("child-a").await.unwrap(), 2);
        assert_eq!(repository.extraction_cursor("child-b").await.unwrap(), 1);
        assert_eq!(
            repository
                .extraction_cursor("parent-session")
                .await
                .unwrap(),
            0
        );

        assert_eq!(
            controller
                .enqueue_terminal(request(
                    "parent-session",
                    "child-a",
                    "run-2",
                    vec![
                        child_a_first.clone(),
                        Message::text(Id("a2".into()), Role::User, "second child A fact")
                    ],
                ))
                .await
                .expect("R3 exact replay"),
            PutMemoryExtractionOutcome::Existing,
            "R3/E4 exact"
        );
        assert!(
            matches!(
                controller
                    .enqueue_terminal(request(
                        "other-parent",
                        "child-a",
                        "run-2",
                        vec![child_a_first, Message::text(Id("a2".into()), Role::User, "second child A fact")],
                    ))
                    .await,
                Err(MemoryExtractionError::IdempotencyConflict(key)) if key == "child-a:run-2"
            ),
            "R3/E4 changed physical owner"
        );

        let legacy = intent();
        assert!(legacy.transcript_snapshot.is_none(), "R4/C4");
        assert_eq!(legacy.logical_thread_id(), legacy.session_id, "R4/E5");
    }

    struct TerminalReader(Vec<Message>);

    impl awaken_agent_contract::thread::read::committed_thread_view::CommittedThreadView
        for TerminalReader
    {
        fn committed_messages(
            &self,
            _thread_id: &awaken_agent_contract::agent::thread::Id,
        ) -> Vec<Message> {
            self.0.clone()
        }

        fn resume_ticket(
            &self,
            _run_id: &awaken_agent_contract::agent::run::Id,
        ) -> Option<awaken_agent_contract::agent::awaiting::ResumeTicket> {
            None
        }

        fn open_wait_for_thread(
            &self,
            _thread_id: &awaken_agent_contract::agent::thread::Id,
        ) -> Option<(
            awaken_agent_contract::agent::run::Id,
            awaken_agent_contract::agent::awaiting::ResumeTicket,
        )> {
            None
        }

        fn run(
            &self,
            _run_id: &awaken_agent_contract::agent::run::Id,
        ) -> Option<awaken_agent_contract::agent::run::Record> {
            None
        }

        fn latest_run(
            &self,
            _thread_id: &awaken_agent_contract::agent::thread::Id,
        ) -> Option<awaken_agent_contract::agent::run::Record> {
            None
        }
    }

    #[derive(Default)]
    struct TerminalExtractionRecorder(Mutex<Vec<(String, TranscriptSnapshot)>>);

    #[async_trait]
    impl MemoryTerminalExtraction for TerminalExtractionRecorder {
        async fn extract_terminal(
            &self,
            terminal: &awaken_runtime_contract::terminal::CommittedTerminalRun,
            transcript: TranscriptSnapshot,
        ) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push((terminal.run_id.0.clone(), transcript));
            Ok(())
        }
    }

    #[tokio::test]
    async fn terminal_observer_reads_only_committed_thread_truth() {
        use awaken_runtime_contract::terminal::{CommittedTerminalRun, RunTerminalObserver};

        let committed = vec![Message::text(Id("m1".into()), Role::User, "remember me")];
        let extraction = Arc::new(TerminalExtractionRecorder::default());
        let observer = MemoryTerminalObserver::new(
            Arc::new(TerminalReader(committed.clone())),
            extraction.clone(),
        );

        observer
            .observe(&CommittedTerminalRun {
                run_id: awaken_agent_contract::agent::run::Id("run-7".into()),
                thread_id: awaken_agent_contract::agent::thread::Id("thread-1".into()),
                cause: awaken_agent_contract::agent::run::EndCause::NaturalEnd,
            })
            .await
            .unwrap();

        let observations = extraction.0.lock().unwrap();
        assert_eq!(observations.len(), 1);
        assert_eq!(observations[0].0, "run-7");
        assert_eq!(observations[0].1.messages(), committed);
        assert_eq!(observations[0].1.reference().end_seq, 1);
    }
}
