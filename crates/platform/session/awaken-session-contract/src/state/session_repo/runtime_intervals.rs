// @formal entrypoint session_runtime_interval.one_nonoverlapping_interval_closes_with_exact_fact
//! Root-CAS reducers for one customer-visible Session Running interval.

use super::{PersistedSession, SessionExecutionState};
use crate::state::SessionRevision;

impl PersistedSession {
    /// Open the one continuous Running interval after the execution transition
    /// has committed its logical owner. Replays and overlapping activities join
    /// the existing interval. `admitted_after_commit_cursor` is the root
    /// Thread's Runtime commit cursor read before this admission.
    pub fn begin_runtime_interval(
        &mut self,
        started_at_unix_ms: u64,
        admitted_after_commit_cursor: u64,
    ) -> bool {
        if !runtime_interval_may_open(
            self.execution == SessionExecutionState::Running,
            self.running_interval.is_some(),
        ) {
            return false;
        }
        let Some(opened_revision) = self.revision.0.checked_add(1).map(SessionRevision) else {
            return false;
        };
        let admitted_after_commit_cursor =
            admitted_after_commit_cursor.max(self.recorded_runtime_commit_cursor());
        self.running_interval = Some(crate::state::SessionRuntimeIntervalStart {
            interval_id: crate::state::stable_fingerprint(&(
                "session-runtime-interval-v1",
                self.session_id.as_str(),
                self.activity_epoch,
            )),
            activity_epoch: self.activity_epoch,
            started_at_unix_ms,
            opened_revision,
            admitted_after_commit_cursor: Some(admitted_after_commit_cursor),
            observations: Vec::new(),
        });
        true
    }

    /// The latest Runtime commit cursor this root has recorded across all
    /// durable batch anchors, settled event observations, ToolReply fences,
    /// interval admission/observation coordinates, and terminal cleanup. Every
    /// Runtime commit an interval opened now owns strictly follows it.
    #[must_use]
    pub fn recorded_runtime_commit_cursor(&self) -> u64 {
        let batch_admission_anchors = self
            .event_batches
            .iter()
            .filter_map(|batch| batch.admission_projection_anchor)
            .map(|anchor| anchor.source_commit_cursor);
        let entry_projection_anchors = self
            .event_batches
            .iter()
            .flat_map(|batch| &batch.events)
            .filter_map(|entry| entry.projection_anchor)
            .map(|anchor| anchor.source_commit_cursor);
        let entry_settlement_anchors = self
            .event_batches
            .iter()
            .flat_map(|batch| &batch.events)
            .filter_map(|entry| entry.dispatch_settlement.as_ref())
            .map(|receipt| receipt.commit_observation_anchor.source_commit_cursor);
        let tool_reply_anchors = self
            .event_batches
            .iter()
            .flat_map(|batch| &batch.events)
            .filter_map(|entry| match &entry.event {
                crate::event::SessionEventCommand::ToolReply { reply, .. } => {
                    reply.answered_pending_commit_cursor
                }
                _ => None,
            });
        let interval_observations = self
            .closed_runtime_intervals
            .iter()
            .flat_map(|interval| &interval.observations)
            .chain(
                self.running_interval
                    .iter()
                    .flat_map(|interval| &interval.observations),
            )
            .map(|observation| observation.source_commit_cursor);
        let interval_admissions = self
            .closed_runtime_intervals
            .iter()
            .filter_map(|interval| interval.admitted_after_commit_cursor)
            .chain(
                self.running_interval
                    .iter()
                    .filter_map(|interval| interval.admitted_after_commit_cursor),
            );
        let cleanup_cursor = self.terminal_cleanup.runtime_commit_cursor().into_iter();
        batch_admission_anchors
            .chain(entry_projection_anchors)
            .chain(entry_settlement_anchors)
            .chain(tool_reply_anchors)
            .chain(interval_observations)
            .chain(interval_admissions)
            .chain(cleanup_cursor)
            .fold(0, u64::max)
    }

    /// A Runtime boundary already committed when this interval was admitted
    /// belongs to the earlier prefix. It may settle a late activity receipt,
    /// but it cannot become an observation or public close of this interval.
    /// Historical intervals with no admission fence retain their legacy rule.
    #[must_use]
    pub fn runtime_observation_precedes_interval_admission(
        &self,
        observation: &crate::state::SessionRuntimeIntervalObservation,
    ) -> bool {
        self.running_interval
            .as_ref()
            .and_then(|interval| interval.admitted_after_commit_cursor)
            .is_some_and(|admitted_after| observation.source_commit_cursor <= admitted_after)
    }

    /// Retain one exact Runtime commit boundary under the activity epoch that
    /// admitted it. Exact replay is a no-op; a conflicting cursor identity or an
    /// observation outside the current interval is rejected.
    pub fn observe_runtime_interval(
        &mut self,
        observation: crate::state::SessionRuntimeIntervalObservation,
    ) -> bool {
        let before_admission = self.runtime_observation_precedes_interval_admission(&observation);
        let legacy_singleton = self.active_activity_epochs.is_empty()
            && self.execution == SessionExecutionState::Running
            && observation.activity_epoch == self.activity_epoch;
        if !legacy_singleton
            && !self
                .active_activity_epochs
                .contains(&observation.activity_epoch)
        {
            return false;
        }
        let Some(interval) = self.running_interval.as_mut() else {
            return false;
        };
        if let Some(existing) = interval.observations.iter().find(|existing| {
            existing.lifecycle_cursor == observation.lifecycle_cursor
                || (existing.activity_epoch == observation.activity_epoch
                    && existing.source_commit_cursor == observation.source_commit_cursor)
        }) {
            return existing == &observation;
        }
        if before_admission {
            return false;
        }
        interval.observations.push(observation);
        interval.observations.sort_by_key(|observation| {
            (
                observation.source_commit_cursor,
                observation.lifecycle_cursor,
                observation.activity_epoch,
            )
        });
        true
    }

    /// Cumulative active time at an observation instant, including the one
    /// currently open interval exactly once. The durable closed total and open
    /// interval are the sole clock ledger; request admission must use this view
    /// rather than inventing a gate-local timer.
    #[must_use]
    pub fn effective_runtime_active_millis(&self, now_unix_ms: u64) -> u64 {
        self.runtime_active_millis.saturating_add(
            self.running_interval
                .as_ref()
                .map(|start| {
                    normalized_runtime_interval_end(start.started_at_unix_ms, now_unix_ms)
                        .saturating_sub(start.started_at_unix_ms)
                })
                .unwrap_or_default(),
        )
    }

    /// Close and remove the current interval. The returned value is committed
    /// through the same root mutation's lifecycle outbox.
    pub fn close_runtime_interval(
        &mut self,
        ended_at_unix_ms: u64,
    ) -> Option<crate::state::SessionRuntimeInterval> {
        let closed_revision = self.revision.0.checked_add(1).map(SessionRevision)?;
        self.running_interval.take().map(|start| {
            let ended_at_unix_ms =
                normalized_runtime_interval_end(start.started_at_unix_ms, ended_at_unix_ms);
            self.runtime_active_millis = self
                .runtime_active_millis
                .saturating_add(ended_at_unix_ms.saturating_sub(start.started_at_unix_ms));
            self.usage_cursor.active_seconds = self.runtime_active_millis / 1_000;
            let interval = crate::state::SessionRuntimeInterval {
                interval_id: start.interval_id,
                activity_epoch: start.activity_epoch,
                started_at_unix_ms: start.started_at_unix_ms,
                ended_at_unix_ms,
                opened_revision: start.opened_revision,
                closed_revision,
                admitted_after_commit_cursor: start.admitted_after_commit_cursor,
                observations: start.observations,
                usage: self.usage_cursor.clone(),
                max_list_cost_minor: self.budget.max_list_cost_minor(),
            };
            self.closed_runtime_intervals.push(interval.clone());
            interval
        })
    }
}

#[must_use]
const fn runtime_interval_may_open(execution_is_running: bool, interval_is_open: bool) -> bool {
    execution_is_running && !interval_is_open
}

#[must_use]
const fn normalized_runtime_interval_end(started_at_unix_ms: u64, ended_at_unix_ms: u64) -> u64 {
    if ended_at_unix_ms < started_at_unix_ms {
        started_at_unix_ms
    } else {
        ended_at_unix_ms
    }
}

#[cfg(kani)]
/// @obligation session_runtime_interval.one_nonoverlapping_interval_closes_with_exact_fact
/// @proof-input-debt free_symbol runtime_interval_may_open execution_is_running
/// @proof-input-debt free_symbol runtime_interval_may_open interval_is_open
#[kani::proof]
fn runtime_intervals_open_once_and_never_close_before_start() {
    let execution_is_running = kani::any();
    let interval_is_open = kani::any();
    assert_eq!(
        runtime_interval_may_open(execution_is_running, interval_is_open),
        execution_is_running && !interval_is_open
    );

    let started_at_unix_ms = kani::any();
    let ended_at_unix_ms = kani::any();
    let normalized = normalized_runtime_interval_end(started_at_unix_ms, ended_at_unix_ms);
    assert!(normalized >= started_at_unix_ms);
    assert_eq!(
        normalized,
        if ended_at_unix_ms < started_at_unix_ms {
            started_at_unix_ms
        } else {
            ended_at_unix_ms
        }
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interval_observation_must_follow_its_durable_admission_cursor() {
        // Causes: F1 an interval is admitted after Runtime commit 7; F2 a
        // boundary belongs to the active epoch at source 6, 7 or 8; F3 source
        // 8 replays exactly or conflicts under its committed identity. Effects:
        // E1 pre/equal boundaries cannot become interval observations; E2 the
        // post-admission boundary is retained once; E3 exact replay is inert and
        // conflicting identity is refused; F4 a legacy interval has no recorded
        // admission fence and preserves its historical observation behavior.
        // Decision rows R1=F1+6/7=>E1; R2=F1+8=>E2;
        // R3=R2+exact/conflicting=>E3; R4=F4+6=>observe. The interval's admission
        // cursor, not a later Session close, owns this causal boundary.
        let mut session =
            super::super::mutation_tests::session("interval-admission", SessionRevision(1));
        session.execution = SessionExecutionState::Running;
        assert_eq!(session.begin_activity_epoch(), Some(1));
        assert!(session.begin_runtime_interval(1_000, 7));
        let observation = |source, run: &str| crate::state::SessionRuntimeIntervalObservation {
            activity_epoch: 1,
            thread_id: awaken_agent_contract::agent::thread::Id("interval-admission".into()),
            run_id: awaken_agent_contract::agent::run::Id(run.into()),
            lifecycle_cursor: awaken_agent_contract::encode_run_lifecycle_cursor(source, 0)
                .unwrap(),
            source_commit_cursor: source,
        };
        for source in [6, 7] {
            assert!(
                !session.observe_runtime_interval(observation(source, "old")),
                "R1"
            );
            assert!(
                session
                    .running_interval
                    .as_ref()
                    .unwrap()
                    .observations
                    .is_empty()
            );
        }
        assert!(
            session.observe_runtime_interval(observation(8, "new")),
            "R2"
        );
        assert!(
            session.observe_runtime_interval(observation(8, "new")),
            "R3 exact"
        );
        assert!(
            !session.observe_runtime_interval(observation(8, "other")),
            "R3 conflict"
        );
        assert_eq!(
            session
                .running_interval
                .as_ref()
                .unwrap()
                .observations
                .len(),
            1
        );
        let mut legacy =
            super::super::mutation_tests::session("legacy-interval", SessionRevision(1));
        legacy.execution = SessionExecutionState::Running;
        assert_eq!(legacy.begin_activity_epoch(), Some(1));
        assert!(legacy.begin_runtime_interval(1_000, 7));
        legacy
            .running_interval
            .as_mut()
            .unwrap()
            .admitted_after_commit_cursor = None;
        let mut legacy_observation = observation(6, "legacy");
        legacy_observation.thread_id =
            awaken_agent_contract::agent::thread::Id("legacy-interval".into());
        assert!(legacy.observe_runtime_interval(legacy_observation), "R4");
    }

    #[test]
    fn closed_interval_retains_all_runtime_boundaries_and_exact_usage() {
        // Causes: C1 two overlapping admitted epochs share one Running interval;
        // C2 each settles from a different committed Thread/Run cursor; C3 only
        // the second settlement removes the last epoch; C4 cumulative usage was
        // observed while the interval was open; C5 close crosses a whole-second
        // boundary. Effects: E1 one interval is retained, not two; E2 both exact
        // observations survive in commit order; E3 opened/closed root revisions
        // fence the interval; E4 historical usage retains token counters and its
        // active seconds is corrected by the close CAS; C6 the same Run resumes
        // in a later interval; C7 a later interval is child-only. Effects E5
        // later intervals retain distinct identities and exact ownership without
        // using Run id as an interval key. Decision rules:
        // R1=C1+C2+!C3=>retain open+E2; R2=C1+C2+C3=>E1+E3;
        // R3=C4+C5=>E4; R4=C6/C7=>E5. Constraints: Runtime remains transcript/counter truth;
        // this vector is the Session root's unbounded replay projection only.
        let mut value =
            super::super::mutation_tests::session("interval-history", SessionRevision(7));
        value.execution = SessionExecutionState::Running;
        assert_eq!(value.begin_activity_epoch(), Some(1));
        assert!(value.begin_runtime_interval(1_000, 0));
        value.revision = SessionRevision(8);
        assert_eq!(value.begin_activity_epoch(), Some(2));
        assert!(!value.begin_runtime_interval(1_100, 0), "R1 one interval");
        value.usage_cursor.by_model.insert(
            "model-a".into(),
            crate::state::ManagedModelUsageCursor {
                input_tokens: 5,
                output_tokens: 3,
                cache_read_tokens: 2,
                cache_creation_tokens: 1,
            },
        );
        for (epoch, thread, run, lifecycle, source) in [
            (1, "interval-history", "run-root", 2_000, 2),
            (2, "child", "run-child", 4_000, 4),
        ] {
            assert!(value.observe_runtime_interval(
                crate::state::SessionRuntimeIntervalObservation {
                    activity_epoch: epoch,
                    thread_id: awaken_agent_contract::agent::thread::Id(thread.into()),
                    run_id: awaken_agent_contract::agent::run::Id(run.into()),
                    lifecycle_cursor: awaken_agent_contract::RunLifecycleCursor(lifecycle),
                    source_commit_cursor: source,
                }
            ));
        }
        assert_eq!(value.settle_activity_epoch(1), Some(false), "R1");
        assert_eq!(value.settle_activity_epoch(2), Some(true), "R2");
        value.revision = SessionRevision(11);
        let closed = value.close_runtime_interval(3_500).expect("R2 close");
        assert_eq!(value.closed_runtime_intervals, vec![closed.clone()], "E1");
        assert_eq!(closed.opened_revision, SessionRevision(8), "E3");
        assert_eq!(closed.closed_revision, SessionRevision(12), "E3");
        assert_eq!(closed.observations.len(), 2, "E2");
        assert_eq!(closed.observations[0].source_commit_cursor, 2, "E2");
        assert_eq!(closed.observations[1].source_commit_cursor, 4, "E2");
        assert_eq!(closed.usage.active_seconds, 2, "E4");
        assert_eq!(closed.usage.by_model["model-a"].input_tokens, 5, "E4");

        for (epoch, thread, lifecycle, source) in [
            (3, "interval-history", 6_000, 6),
            (4, "child-only", 8_000, 8),
        ] {
            assert_eq!(value.begin_activity_epoch(), Some(epoch), "R4 setup");
            assert!(value.begin_runtime_interval(epoch * 1_000, 0));
            value.revision = SessionRevision(value.revision.0 + 1);
            assert!(value.observe_runtime_interval(
                crate::state::SessionRuntimeIntervalObservation {
                    activity_epoch: epoch,
                    thread_id: awaken_agent_contract::agent::thread::Id(thread.into()),
                    run_id: awaken_agent_contract::agent::run::Id("run-root".into()),
                    lifecycle_cursor: awaken_agent_contract::RunLifecycleCursor(lifecycle),
                    source_commit_cursor: source,
                },
            ));
            assert_eq!(value.settle_activity_epoch(epoch), Some(true));
            let next = value
                .close_runtime_interval(epoch * 1_000 + 500)
                .expect("R4 close");
            assert_ne!(next.interval_id, closed.interval_id, "R4/E5");
            assert_eq!(next.observations[0].thread_id.0, thread, "R4/E5");
            value.revision = SessionRevision(value.revision.0 + 1);
        }
        assert_eq!(value.closed_runtime_intervals.len(), 3, "R4/E5");
    }

    #[test]
    fn revision_exhaustion_preserves_the_open_interval_for_fail_closed_retry() {
        // Cause/effect graph: C1 revision MAX-1 may open an interval at the
        // prospective MAX revision; C2 the aggregate reaches revision MAX before
        // close; C3 another aggregate is already at MAX before open. Effects: E1
        // C1 opens exactly; E2 C2 returns None without taking/mutating the open
        // interval, usage, or closed history; E3 C3 refuses to open. Decision
        // rules X1=C1=>E1; X2=C1+C2=>E2; X3=C3=>E3. The repository's adjacent
        // mutation test owns the matching RevisionExhausted CAS error.
        let mut value = super::super::mutation_tests::session(
            "interval-revision-exhausted",
            SessionRevision(u64::MAX - 1),
        );
        value.execution = SessionExecutionState::Running;
        assert_eq!(value.begin_activity_epoch(), Some(1));
        assert!(value.begin_runtime_interval(1_000, 0), "X1/E1");
        let open = value.running_interval.clone();
        value.revision = SessionRevision(u64::MAX);
        assert!(value.close_runtime_interval(2_000).is_none(), "X2/E2");
        assert_eq!(value.running_interval, open, "X2/E2");
        assert!(value.closed_runtime_intervals.is_empty(), "X2/E2");
        assert_eq!(value.runtime_active_millis, 0, "X2/E2");

        let mut never_opened = super::super::mutation_tests::session(
            "interval-open-revision-exhausted",
            SessionRevision(u64::MAX),
        );
        never_opened.execution = SessionExecutionState::Running;
        assert_eq!(never_opened.begin_activity_epoch(), Some(1));
        assert!(!never_opened.begin_runtime_interval(1_000, 0), "X3/E3");
        assert!(never_opened.running_interval.is_none(), "X3/E3");
    }

    #[test]
    fn recorded_runtime_commit_cursor_covers_pre_interval_settlements_and_monotone_floor() {
        // Cause/effect graph for pre-realization settled Runtime commits:
        // C1 batch admission anchor=0, but entry settled before any interval opened
        //    with entry.projection_anchor=1 and dispatch_settlement=1;
        // C2 entry has a later projection_anchor=3 without dispatch_settlement;
        // C3 a ToolReply carries answered_pending_commit_cursor=5;
        // C4 a prior closed interval carried admitted_after_commit_cursor=7 with
        //    no observations;
        // C5 caller opens a new interval passing stale admitted_after=0.
        // Effects: E1 recorded_runtime_commit_cursor returns the exact maximum
        // across all retained Runtime commit coordinates; E2 begin_runtime_interval
        // clamps admitted_after_commit_cursor upward to at least that maximum so
        // no newly opened interval can retroactively swallow an already-settled
        // fallback boundary.
        let mut session =
            super::super::mutation_tests::session("pre-realization-cursor", SessionRevision(10));
        let mut batch = crate::event::SessionEventBatch::compile(
            &session.session_id,
            "batch-1",
            vec![crate::event::SessionEventInput::UserMessage {
                content: vec![awaken_agent_contract::agent::content::ContentBlock::text(
                    "cancelled before ready",
                )],
            }],
        )
        .unwrap();
        batch.admitted_revision = SessionRevision(14);
        batch.admission_projection_anchor = Some(crate::event::SessionEventProjectionAnchor {
            source_commit_cursor: 0,
        });
        batch.events[0].processed = true;
        batch.events[0].projection_anchor = Some(crate::event::SessionEventProjectionAnchor {
            source_commit_cursor: 1,
        });
        batch.events[0].dispatch_settlement =
            Some(crate::event::SessionEventDispatchSettlementReceipt {
                session_activity_epoch: 15,
                commit_observation_anchor: crate::event::SessionEventProjectionAnchor {
                    source_commit_cursor: 1,
                },
            });
        session.event_batches.push(batch);
        assert_eq!(session.recorded_runtime_commit_cursor(), 1, "C1/E1");

        session.event_batches[0].events[0].projection_anchor =
            Some(crate::event::SessionEventProjectionAnchor {
                source_commit_cursor: 3,
            });
        assert_eq!(session.recorded_runtime_commit_cursor(), 3, "C2/E1");

        session
            .closed_runtime_intervals
            .push(crate::state::SessionRuntimeInterval {
                interval_id: "unobserved-prior".into(),
                activity_epoch: 16,
                started_at_unix_ms: 100,
                ended_at_unix_ms: 200,
                opened_revision: SessionRevision(16),
                closed_revision: SessionRevision(17),
                admitted_after_commit_cursor: Some(7),
                observations: Vec::new(),
                usage: Default::default(),
                max_list_cost_minor: None,
            });
        assert_eq!(session.recorded_runtime_commit_cursor(), 7, "C4/E1");

        session.execution = SessionExecutionState::Running;
        assert_eq!(session.begin_activity_epoch(), Some(1));
        assert!(session.begin_runtime_interval(1_000, 0), "C5/E2");
        assert_eq!(
            session
                .running_interval
                .as_ref()
                .unwrap()
                .admitted_after_commit_cursor,
            Some(7),
            "C5/E2 begin_runtime_interval must never regress below recorded cursor"
        );
    }
}
