// @formal surface requirement=session.lifecycle.session_state
// @formal reason: This source implements the repository-controlled session product boundary and is
// @formal reason: classified against its product requirement; this link is not a formal-proof claim.
//! Bounded per-Thread replay of the current Step's best-effort live preview.
//!
//! A client that loses its stream mid-Run reconnects after the deltas it
//! missed were broadcast. The hub keeps the latest Step's preview of each
//! Thread so the reconnecting observer can replay it before the live tail.
//! It is never committed truth: overflow, eviction, or a Step boundary simply
//! empties it and the committed projection finishes the response.
//!
//! Decision table (cause → effect on one Thread's backlog):
//!
//! | Rule | publication | effect |
//! |---|---|---|
//! | B1 | live delta of the retained Run and Step | appended; adjacent deltas of the same response, kind and tool merge |
//! | B2 | live delta of another Run, a later Step, or a newer claim epoch | backlog restarts with this delta |
//! | B3 | live delta of an earlier Step or an older claim epoch of the retained Run | ignored (a late or fenced frame never reopens a Step) |
//! | B4 | committed messages or a Step end | backlog removed |
//! | B5 | retained preview text exceeds [`MAX_BACKLOG_BYTES`] | backlog emptied and closed until B2/B4 |
//! | B6 | a new Thread beyond [`MAX_BACKLOG_THREADS`] | the least recently published Thread is evicted |
//! | B7 | a fact, or a delta without a response coordinate | ignored |

use std::collections::HashMap;

use awaken_agent_contract::event::{AgentEvent, Delta};
use awaken_lease_contract::fence::Epoch;
use awaken_session_execution_contract::ThreadLiveObservation;

use super::ThreadEvent;

/// Retained Threads per hub. One entry exists only while a Thread streams.
pub(crate) const MAX_BACKLOG_THREADS: usize = 1_024;
/// Retained preview text per Thread.
pub(crate) const MAX_BACKLOG_BYTES: usize = 1 << 20;

#[derive(Default)]
pub(crate) struct PreviewBacklogs {
    threads: HashMap<String, Backlog>,
    clock: u64,
}

struct Backlog {
    run_id: String,
    step: usize,
    /// Unclaimed local previews (`None`) order before every claimed epoch.
    epoch: Option<Epoch>,
    entries: Vec<ThreadLiveObservation>,
    bytes: usize,
    overflowed: bool,
    touched: u64,
}

impl PreviewBacklogs {
    /// Apply one publication for `thread` (rules B1–B7).
    pub(crate) fn record(&mut self, thread: &str, event: &ThreadEvent) {
        match event {
            ThreadEvent::Live(observation) => self.append(
                thread,
                ThreadLiveObservation {
                    observation: observation.clone(),
                    epoch: None,
                },
            ),
            ThreadEvent::ClaimedLive(live) => self.append(thread, live.clone()),
            ThreadEvent::Committed(_) | ThreadEvent::StepEnded { .. } => {
                self.threads.remove(thread);
            }
            ThreadEvent::AgentLaunch { .. } => {}
        }
    }

    /// The retained preview, in publication order; empty after overflow.
    pub(crate) fn snapshot(&self, thread: &str) -> Vec<ThreadLiveObservation> {
        self.threads
            .get(thread)
            .filter(|backlog| !backlog.overflowed)
            .map(|backlog| backlog.entries.clone())
            .unwrap_or_default()
    }

    fn append(&mut self, thread: &str, live: ThreadLiveObservation) {
        let AgentEvent::Delta(delta) = &live.observation.event.kind else {
            return;
        };
        let Some(response) = live.observation.assistant_response.as_ref() else {
            return;
        };
        let size = delta_len(delta);
        let run_id = live.observation.event.run_id.0.as_str();
        let epoch = live.epoch;
        self.clock += 1;
        let clock = self.clock;
        if !self.threads.contains_key(thread) && self.threads.len() >= MAX_BACKLOG_THREADS {
            self.evict_oldest();
        }
        let backlog = self
            .threads
            .entry(thread.to_owned())
            .or_insert_with(|| Backlog {
                run_id: run_id.to_owned(),
                step: response.step,
                epoch,
                entries: Vec::new(),
                bytes: 0,
                overflowed: false,
                touched: clock,
            });
        let same_run = backlog.run_id == run_id;
        if same_run && (response.step < backlog.step || epoch < backlog.epoch) {
            return;
        }
        if !same_run || response.step > backlog.step || epoch > backlog.epoch {
            backlog.run_id = run_id.to_owned();
            backlog.step = response.step;
            backlog.epoch = epoch;
            backlog.entries.clear();
            backlog.bytes = 0;
            backlog.overflowed = false;
        }
        backlog.touched = clock;
        if backlog.overflowed {
            return;
        }
        if backlog.bytes + size > MAX_BACKLOG_BYTES {
            backlog.overflowed = true;
            backlog.entries.clear();
            backlog.bytes = 0;
            return;
        }
        backlog.bytes += size;
        if let Some(last) = backlog.entries.last_mut()
            && merge(last, &live)
        {
            return;
        }
        backlog.entries.push(live);
    }

    fn evict_oldest(&mut self) {
        if let Some(oldest) = self
            .threads
            .iter()
            .min_by_key(|(_, backlog)| backlog.touched)
            .map(|(thread, _)| thread.clone())
        {
            self.threads.remove(&oldest);
        }
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.threads.len()
    }
}

fn delta_len(delta: &Delta) -> usize {
    match delta {
        Delta::TextDelta { delta } | Delta::ReasoningDelta { delta } => delta.len(),
        Delta::ToolCallDelta {
            id,
            name,
            args_delta,
        } => id.len() + name.len() + args_delta.len(),
    }
}

/// Merge `next` into `last` when both continue the same response, kind and
/// tool call under the same claim epoch. The merged entry keeps the newest
/// preview sequence, so it still orders before every later frame.
fn merge(last: &mut ThreadLiveObservation, next: &ThreadLiveObservation) -> bool {
    if last.epoch != next.epoch
        || last.observation.event.run_id != next.observation.event.run_id
        || last.observation.assistant_response != next.observation.assistant_response
    {
        return false;
    }
    let (AgentEvent::Delta(previous), AgentEvent::Delta(following)) = (
        &mut last.observation.event.kind,
        &next.observation.event.kind,
    ) else {
        return false;
    };
    let merged = match (previous, following) {
        (Delta::TextDelta { delta }, Delta::TextDelta { delta: more })
        | (Delta::ReasoningDelta { delta }, Delta::ReasoningDelta { delta: more }) => {
            delta.push_str(more);
            true
        }
        (
            Delta::ToolCallDelta {
                id,
                name,
                args_delta,
            },
            Delta::ToolCallDelta {
                id: next_id,
                name: next_name,
                args_delta: more,
            },
        ) if id == next_id && name == next_name => {
            args_delta.push_str(more);
            true
        }
        _ => false,
    };
    if merged {
        last.observation.preview_sequence = next.observation.preview_sequence;
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::message::{Id, Message, Role};
    use awaken_agent_contract::agent::run::Id as RunId;
    use awaken_agent_contract::agent::thread::Id as ThreadId;
    use awaken_agent_contract::stream::event::Observation;

    fn delta(run: &str, step: usize, response: usize, delta: Delta) -> ThreadEvent {
        ThreadEvent::Live(Observation::assistant_delta(
            RunId(run.into()),
            ThreadId("t".into()),
            step,
            response,
            AgentEvent::Delta(delta),
        ))
    }

    fn text(run: &str, step: usize, chunk: &str) -> ThreadEvent {
        delta(
            run,
            step,
            0,
            Delta::TextDelta {
                delta: chunk.into(),
            },
        )
    }

    fn tool(run: &str, step: usize, id: &str, args: &str) -> ThreadEvent {
        delta(
            run,
            step,
            0,
            Delta::ToolCallDelta {
                id: id.into(),
                name: "search".into(),
                args_delta: args.into(),
            },
        )
    }

    fn kinds(backlog: &[ThreadLiveObservation]) -> Vec<Delta> {
        backlog
            .iter()
            .map(|live| match &live.observation.event.kind {
                AgentEvent::Delta(delta) => delta.clone(),
                AgentEvent::Fact(fact) => panic!("backlog retained a fact {fact:?}"),
            })
            .collect()
    }

    #[test]
    fn same_step_deltas_merge_by_response_kind_and_tool() {
        // B1: adjacent text merges; a tool call starts a new entry; its suffixes
        // merge; a different tool id and a later response stay separate.
        let mut backlogs = PreviewBacklogs::default();
        for event in [
            text("r", 1, "Hel"),
            text("r", 1, "lo"),
            tool("r", 1, "c1", "{\"q\":"),
            tool("r", 1, "c1", "1}"),
            tool("r", 1, "c2", "{}"),
            delta(
                "r",
                1,
                1,
                Delta::TextDelta {
                    delta: "more".into(),
                },
            ),
        ] {
            backlogs.record("t", &event);
        }
        assert_eq!(
            kinds(&backlogs.snapshot("t")),
            vec![
                Delta::TextDelta {
                    delta: "Hello".into()
                },
                Delta::ToolCallDelta {
                    id: "c1".into(),
                    name: "search".into(),
                    args_delta: "{\"q\":1}".into()
                },
                Delta::ToolCallDelta {
                    id: "c2".into(),
                    name: "search".into(),
                    args_delta: "{}".into()
                },
                Delta::TextDelta {
                    delta: "more".into()
                },
            ]
        );
    }

    #[test]
    fn a_later_step_or_run_restarts_and_an_earlier_step_is_ignored() {
        // B2 and B3.
        let mut backlogs = PreviewBacklogs::default();
        backlogs.record("t", &text("r", 1, "first"));
        backlogs.record("t", &text("r", 2, "second"));
        backlogs.record("t", &text("r", 1, "late"));
        assert_eq!(
            kinds(&backlogs.snapshot("t")),
            vec![Delta::TextDelta {
                delta: "second".into()
            }]
        );
        backlogs.record("t", &text("r2", 0, "next run"));
        assert_eq!(
            kinds(&backlogs.snapshot("t")),
            vec![Delta::TextDelta {
                delta: "next run".into()
            }]
        );
    }

    #[test]
    fn a_newer_claim_epoch_restarts_and_a_fenced_one_is_ignored() {
        // B2/B3 for claim epochs: a superseded attempt never mixes into the
        // retained preview of its successor.
        let claimed = |generation: u64, chunk: &str| {
            let ThreadEvent::Live(observation) = text("r", 0, chunk) else {
                unreachable!()
            };
            ThreadEvent::ClaimedLive(ThreadLiveObservation {
                observation,
                epoch: Epoch::from_persisted(generation),
            })
        };
        let mut backlogs = PreviewBacklogs::default();
        backlogs.record("t", &claimed(2, "old"));
        backlogs.record("t", &claimed(3, "new"));
        backlogs.record("t", &claimed(2, "fenced"));
        backlogs.record("t", &claimed(3, "er"));
        assert_eq!(
            kinds(&backlogs.snapshot("t")),
            vec![Delta::TextDelta {
                delta: "newer".into()
            }]
        );
    }

    #[test]
    fn commits_and_step_ends_remove_the_backlog() {
        // B4.
        for boundary in [
            ThreadEvent::Committed(vec![Message::text(Id("m".into()), Role::Assistant, "x")]),
            ThreadEvent::StepEnded { awaiting: false },
        ] {
            let mut backlogs = PreviewBacklogs::default();
            backlogs.record("t", &text("r", 0, "x"));
            backlogs.record("t", &boundary);
            assert!(backlogs.snapshot("t").is_empty());
            assert_eq!(backlogs.len(), 0);
        }
    }

    #[test]
    fn overflow_closes_the_backlog_until_the_next_step() {
        // B5: a truncated prefix is never replayed as if complete.
        let mut backlogs = PreviewBacklogs::default();
        backlogs.record("t", &text("r", 0, "a"));
        backlogs.record("t", &text("r", 0, &"x".repeat(MAX_BACKLOG_BYTES)));
        assert!(backlogs.snapshot("t").is_empty());
        backlogs.record("t", &text("r", 0, "b"));
        assert!(backlogs.snapshot("t").is_empty(), "closed for the step");
        backlogs.record("t", &text("r", 1, "c"));
        assert_eq!(
            kinds(&backlogs.snapshot("t")),
            vec![Delta::TextDelta { delta: "c".into() }]
        );
    }

    #[test]
    fn the_least_recently_published_thread_is_evicted_at_the_bound() {
        // B6.
        let mut backlogs = PreviewBacklogs::default();
        for index in 0..MAX_BACKLOG_THREADS {
            backlogs.record(&format!("t{index}"), &text("r", 0, "x"));
        }
        backlogs.record("t0", &text("r", 0, "y"));
        backlogs.record("new", &text("r", 0, "z"));
        assert_eq!(backlogs.len(), MAX_BACKLOG_THREADS);
        assert!(backlogs.snapshot("t1").is_empty(), "t1 was the oldest");
        assert!(!backlogs.snapshot("t0").is_empty());
        assert!(!backlogs.snapshot("new").is_empty());
    }

    #[test]
    fn facts_and_uncoordinated_deltas_are_not_retained() {
        // B7.
        let mut backlogs = PreviewBacklogs::default();
        backlogs.record(
            "t",
            &ThreadEvent::Live(Observation::from(
                awaken_agent_contract::stream::event::Event {
                    run_id: RunId("r".into()),
                    kind: AgentEvent::Delta(Delta::TextDelta { delta: "x".into() }),
                },
            )),
        );
        backlogs.record(
            "t",
            &ThreadEvent::Live(Observation::assistant_delta(
                RunId("r".into()),
                ThreadId("t".into()),
                0,
                0,
                AgentEvent::Fact(awaken_agent_contract::event::Fact::RunStarted),
            )),
        );
        assert!(backlogs.snapshot("t").is_empty());
        assert_eq!(backlogs.len(), 0);
    }
}
