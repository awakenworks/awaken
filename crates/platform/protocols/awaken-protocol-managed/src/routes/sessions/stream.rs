// @formal entrypoint session.runtime_projection_delivery_preserves_exact_payload_digest_and_monotonic_completion
// @formal evidence session.runtime_projection_logical_deletion_requires_positive_exact_scoped_evidence
//! Managed SSE delivery over the one committed projection and live preview port.

#[cfg_attr(not(test), expect(clippy::wildcard_imports))]
use super::*;
use crate::types::OutboundKind;
use awaken_time::mono::MonoDeadline;

// Private authority is freshly checked on every connection. An already
// admitted stream may finish or deliver until this absolute deadline.
const PRIVATE_STREAM_LIFETIME: std::time::Duration = std::time::Duration::from_secs(30);

pub(super) fn private_stream_deadline(state: &ManagedState) -> Option<MonoDeadline> {
    state
        .private_binding
        .as_ref()
        .map(|_| MonoDeadline::after(PRIVATE_STREAM_LIFETIME))
}

fn before_deadline<S: Stream>(
    stream: S,
    deadline: Option<MonoDeadline>,
) -> impl Stream<Item = S::Item> {
    async_stream::stream! {
        tokio::pin!(stream);
        let Some(deadline) = deadline else {
            while let Some(item) = tokio_stream::StreamExt::next(&mut stream).await {
                yield item;
            }
            return;
        };
        let expiry = tokio::time::sleep_until(deadline.instant());
        tokio::pin!(expiry);
        loop {
            // The monotonic check also handles a stalled body or an already
            // buffered replay before the timer has been polled.
            if deadline.has_passed() {
                break;
            }
            tokio::select! {
                biased;
                () = &mut expiry => break,
                item = tokio_stream::StreamExt::next(&mut stream) => {
                    match item {
                        Some(item) if !deadline.has_passed() => yield item,
                        _ => break,
                    }
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SseTerminalScope {
    /// Session and primary-Thread streams close only at the aggregate boundary.
    Session,
    /// A child-Thread stream closes at that child's idle/terminated boundary.
    ChildThread,
}

/// The terminal committed events that close this exact SSE projection. A child
/// idle is observable on the primary stream but is never the Session terminal.
fn is_terminal(frame: &StreamFrame, scope: SseTerminalScope) -> bool {
    matches!(
        frame,
        StreamFrame::Committed(e)
            if matches!(
                e.type_str(),
                "session.status_idle"
                    | awaken_session_contract::SESSION_TERMINATED
                    | "session.deleted"
            )
                || (scope == SseTerminalScope::ChildThread
                    && matches!(
                        e.type_str(),
                        "session.thread_status_idle" | "session.thread_status_terminated"
                    ))
    )
}

/// Track whether the newest Run represented in a replay snapshot has reached a
/// terminal event. Usage and telemetry are committed after `status_idle`, so
/// simply asking whether the final snapshot event is terminal leaves a
/// send-then-stream client tailing forever. Conversely, an older idle must not
/// close a stream after a newer input or running marker has started another Run.
pub(super) fn replay_is_terminal_after(
    current: bool,
    event_type: &str,
    scope: SseTerminalScope,
) -> bool {
    replay_terminal_transition(event_type, scope).unwrap_or(current)
}

fn replay_terminal_transition(event_type: &str, scope: SseTerminalScope) -> Option<bool> {
    match event_type {
        "session.status_idle" | awaken_session_contract::SESSION_TERMINATED | "session.deleted" => {
            Some(true)
        }
        "session.thread_status_idle" | "session.thread_status_terminated"
            if scope == SseTerminalScope::ChildThread =>
        {
            Some(true)
        }
        "session.thread_status_running" | "session.thread_status_rescheduled"
            if scope == SseTerminalScope::ChildThread =>
        {
            Some(false)
        }
        "session.thread_status_idle"
        | "session.thread_status_terminated"
        | "session.thread_status_running"
        | "session.thread_status_rescheduled" => None,
        "user.message"
        | "user.tool_confirmation"
        | "user.custom_tool_result"
        | "user.tool_result"
        | "user.define_outcome"
        | "user.interrupt"
        | "session.status_running"
        | "session.status_rescheduled" => Some(false),
        _ => None,
    }
}

pub(super) fn parse_last_event_id(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn snapshot_resume_index(events: &[Event], last_event_id: Option<&str>) -> usize {
    let Some(cursor) = last_event_id else {
        return 0;
    };
    events
        .iter()
        .position(|event| event.id == cursor)
        .map_or(0, |index| index + 1)
}

fn sse_frame(
    frame: &StreamFrame,
    api_version: crate::common::api_version::ManagedApiVersion,
    presentation: crate::event_presentation::AgentDefinitionPresentation,
) -> SseEvent {
    // The SDK dispatches on the SSE `event:` name; the JSON body carries the same
    // `type` plus the fields (committed event, or a stream-only preview).
    let mut sse = SseEvent::default().event(frame.type_str());
    if let StreamFrame::Committed(event) = frame
        && !crate::state::is_transient_event_id(&event.id)
    {
        sse = sse.id(event.id.clone());
    }
    sse.data(match frame {
        StreamFrame::Committed(event) => serde_json::to_string(
            &api_version
                .wrap(event)
                .with_agent_presentation(presentation),
        )
        .expect("Event serializes"),
        StreamFrame::Preview(_) => frame.data(),
    })
}

fn accept_preview_frame(
    frame: &crate::types::PreviewFrame,
    selection: PreviewSelection,
    accepted_ids: &mut HashSet<String>,
) -> bool {
    match frame {
        crate::types::PreviewFrame::EventStart { event } => {
            selection.accepts(&event.event_type) && accepted_ids.insert(event.id.clone())
        }
        crate::types::PreviewFrame::EventDelta { event_id, .. } => accepted_ids.contains(event_id),
    }
}

/// One connection observation over the existing committed projection. Its
/// cursor indexes published changes; it is neither durable truth nor a lease.
pub(super) struct LiveSseSource {
    pub(super) state: Arc<ManagedState>,
    pub(super) refresh: crate::state::SessionSseRefresh,
    pub(super) session_id: String,
    pub(super) owner_scope: String,
    pub(super) revision: u64,
    pub(super) current: bool,
    pub(super) deadline: Option<MonoDeadline>,
    pub(super) api_version: ManagedApiVersion,
    pub(super) last_event_id: Option<String>,
}

/// Snapshot, broadcast wake, silent-period reconciliation and lag recovery all
/// read the same published Event index. Previews remain connection-local.
pub(super) fn live_sse_stream<F>(
    source: LiveSseSource,
    snapshot: crate::state::StreamReplay,
    mut rx: crate::state::SessionEventSubscription,
    previews: PreviewSelection,
    terminal_scope: SseTerminalScope,
    project: F,
    thread_preview: Option<(
        Box<dyn awaken_session_execution_contract::SessionThreadLiveSubscription>,
        ThreadPreviewProjector,
    )>,
) -> impl Stream<Item = Result<SseEvent, StateError>>
where
    F: Fn(Event) -> Option<Event> + Send + Sync + 'static,
{
    let deadline = source.deadline;
    let api_version = source.api_version;
    let last_event_id = source.last_event_id;
    let presentation = source.state.agent_definition_presentation;
    let snapshot = snapshot.into_events();
    let stream = async_stream::stream! {
        // Committed identities and their immutable payloads were already
        // validated by publication. Only process-local overlays need connection
        // deduplication; the rest is delivered by the shared change index.
        let mut transient_delivery = CommittedEventDelivery::default();
        let mut admit = |event: &Event| {
            if crate::state::is_transient_event_id(&event.id) {
                transient_delivery.accept(event)
            } else {
                Ok(true)
            }
        };
        let mut preview_event_ids = HashSet::new();
        let mut thread_preview = thread_preview;
        let mut terminal_hint = false;
        let mut current = source.current;
        let mut cursor = (source.revision, usize::MAX);
        let resume_from = snapshot_resume_index(&snapshot, last_event_id.as_deref());
        for (index, event) in snapshot.iter().cloned().enumerate() {
            let Some(event) = project(event) else { continue; };
            // Replay the current interruption/running state before live input.
            // Closed response ids are checked against the shared index instead
            // of filling each connection with every historical response id.
            if let Some((_, projector)) = thread_preview.as_mut()
                && matches!(&event.kind,
                    OutboundKind::UserInterrupt { .. }
                    | OutboundKind::SessionStatusRunning {}
                    | OutboundKind::SessionThreadStatusRunning { .. }) {
                let _ = projector.observe_committed(&event);
            }
            terminal_hint = replay_is_terminal_after(terminal_hint, event.type_str(), terminal_scope);
            if index < resume_from {
                continue;
            }
            match admit(&event) {
                Ok(true) => yield Ok(sse_frame(&StreamFrame::Committed(event), api_version, presentation)),
                Ok(false) => {},
                Err(error) => { yield Err(error); return; },
            }
        }
        drop(snapshot);
        let mut observation = source.refresh.interval();
        observation.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut tail_due = true;
        let mut refresh_due = !current;
        // The HTTP body may remain unpolled after subscription while commits
        // accumulate. Probe its indexed tail once before delivering it in
        // change order; if anything changed, catch up in canonical order.
        let mut canonical_catchup_due = true;
        loop {
            if refresh_due {
                refresh_due = false;
                current = match source.refresh.periodic(&source.state).await
                {
                    Ok(ProjectionObservationDecision::UseRefreshed) => true,
                    Ok(_) => false,
                    Err(_) => {
                        tracing::debug!(session_id = %source.session_id,
                            "Managed stream awaits a coherent committed projection");
                        false
                    }
                };
                tail_due = true;
            }
            if !current
                && let Ok(Some(event)) = source.state.observe_committed_session_deletion(
                    &source.session_id, &source.owner_scope).await
            {
                match admit(&event) {
                    Ok(true) => yield Ok(sse_frame(&StreamFrame::Committed(event), api_version, presentation)),
                    Ok(false) => {},
                    Err(error) => { yield Err(error); return; },
                }
                break;
            }
            if tail_due {
                if canonical_catchup_due && !current {
                    tail_due = false;
                    continue;
                }
                let indexed = match source.state.stream_delivery_page(&source.session_id, cursor) {
                    Ok(page) => page,
                    Err(StateError::NotFound) => {
                        // Deletion may remove the cache between snapshot and
                        // this read. The exact durable fact is observed next.
                        current = false;
                        tail_due = false;
                        continue;
                    },
                    Err(error) => { yield Err(error); return; },
                };
                // A lagged receiver lost change-order frames. Re-subscribe
                // before reading the one published canonical vector, then
                // resume the indexed tail at that cache revision. The same
                // delivery equality kernel below suppresses already sent ids
                // and allows only None->timestamp enrichment.
                let page: Box<dyn Iterator<Item = ((u64, usize), Event)> + Send> = if canonical_catchup_due {
                    if indexed.is_empty() {
                        canonical_catchup_due = false;
                        tail_due = false;
                        continue;
                    }
                    let (canonical, receiver, revision) = match source.state
                        .stream_projection_subscribe(&source.session_id) {
                            Ok(snapshot) => snapshot,
                            Err(StateError::NotFound) => {
                                current = false;
                                tail_due = false;
                                continue;
                            },
                            Err(error) => { yield Err(error); return; },
                        };
                    rx = receiver;
                    let after = cursor;
                    cursor = (revision, usize::MAX);
                    canonical_catchup_due = false;
                    tail_due = false;
                    Box::new((0..canonical.events.len()).filter_map(move |index| {
                        let event = &canonical.events[index];
                        (crate::state::is_transient_event_id(&event.id) || canonical.changed_after(&event.id, after))
                            .then(|| (cursor, event.clone()))
                    }))
                } else {
                    tail_due = indexed.len() == ManagedState::STREAM_DELIVERY_PAGE_SIZE;
                    Box::new(indexed.into_iter())
                };
                for (position, event) in page {
                    cursor = position;
                    let Some(event) = project(event) else { continue; };
                    match admit(&event) {
                        Ok(false) => continue,
                        Err(error) => { yield Err(error); return; },
                        Ok(true) => {},
                    }
                    if let Some((_, projector)) = thread_preview.as_mut() {
                        for preview in projector.observe_committed(&event) {
                            if accept_preview_frame(&preview, previews, &mut preview_event_ids) {
                                yield Ok(sse_frame(&StreamFrame::Preview(preview), api_version, presentation));
                            }
                        }
                    }
                    terminal_hint |= is_terminal(&StreamFrame::Committed(event.clone()), terminal_scope);
                    yield Ok(sse_frame(&StreamFrame::Committed(event), api_version, presentation));
                }
                if tail_due { continue; }
            }
            if terminal_hint && current {
                // An earlier complete observation cannot close a newer
                // activity accepted through another replica. Reobserve the
                // original source before terminal admission, then drain any
                // newly published changes before folding its canonical order.
                current = matches!(source.state
                    .refresh_committed_events_for_observation(&source.session_id, None).await,
                    Ok(ProjectionObservationDecision::UseRefreshed));
                if !current { continue; }
                match source.state.stream_delivery_page(&source.session_id, cursor) {
                    Ok(page) if !page.is_empty() => {
                        tail_due = true;
                        continue;
                    }
                    Ok(_) => {},
                    Err(error) => { yield Err(error); return; },
                }
                // A completion enrichment of an old inbound id is not a new
                // activity. Fold canonical order, rather than delivery order,
                // before deciding whether this scope actually finished.
                let canonical = match source.state.stream_projection_subscribe(&source.session_id) {
                    Ok((events, _, _)) => events,
                    Err(error) => { yield Err(error); return; },
                };
                let terminal = canonical.lifecycle_events().cloned().filter_map(&project)
                    .find_map(|event| replay_terminal_transition(event.type_str(), terminal_scope))
                    .unwrap_or(false);
                if terminal { break; }
                terminal_hint = false;
            }
            tokio::select! {
                biased;
                _ = observation.tick() => { refresh_due = true; }
                received = rx.recv() => match received {
                    Ok(event) if matches!(event.kind, crate::types::OutboundKind::SessionDeleted {}) => {
                        // This producer has already committed the deletion. Its
                        // root is gone and cannot be reconstructed as history.
                        match admit(&event) {
                            Ok(true) => yield Ok(sse_frame(&StreamFrame::Committed(event), api_version, presentation)),
                            Ok(false) => {},
                            Err(error) => { yield Err(error); return; },
                        }
                        break;
                    }
                    Ok(_) => { tail_due = true; }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        refresh_due = true;
                        canonical_catchup_due = true;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                },
                live = async {
                    match thread_preview.as_mut() {
                        Some((subscription, _)) => subscription.recv().await,
                        None => std::future::pending().await,
                    }
                } => match live {
                    Ok(Some(live)) => {
                        let frames = thread_preview.as_mut().expect("live subscription exists")
                            .1.project_checked(live.observation, live.epoch, |event_id| {
                                crate::state::preview_was_closed(
                                    &source.state, &source.session_id, event_id
                                ).unwrap_or(true)
                            });
                        for frame in frames {
                            if accept_preview_frame(&frame, previews, &mut preview_event_ids) {
                                yield Ok(sse_frame(&StreamFrame::Preview(frame), api_version, presentation));
                            }
                        }
                    }
                    Ok(None) | Err(_) => thread_preview = None,
                },
            }
        }
    };
    before_deadline(stream, deadline)
}

#[cfg(test)]
mod deadline_tests {
    use super::*;
    use std::time::Duration;
    use tokio_stream::{StreamExt, iter, pending};

    #[tokio::test]
    async fn private_stream_expires_while_idle_and_refuses_queued_bytes_after_expiry() {
        let expired = before_deadline(iter([1_u8, 2]), Some(MonoDeadline::after(Duration::ZERO)));
        tokio::pin!(expired);
        assert_eq!(expired.next().await, None);
        let idle = before_deadline(
            pending::<u8>(),
            Some(MonoDeadline::after(Duration::from_millis(5))),
        );
        tokio::pin!(idle);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), idle.next())
                .await
                .unwrap(),
            None
        );
        assert_eq!(
            before_deadline(iter([1_u8, 2]), None)
                .collect::<Vec<_>>()
                .await,
            vec![1, 2]
        );
    }

    #[test]
    fn last_event_id_resumes_snapshot_after_matching_event_and_falls_back_on_unknown() {
        let mut headers = axum::http::HeaderMap::new();
        assert_eq!(parse_last_event_id(&headers), None);
        headers.insert("last-event-id", "  sevt_02  ".parse().unwrap());
        assert_eq!(parse_last_event_id(&headers).as_deref(), Some("sevt_02"));

        let events = vec![
            Event {
                id: "sevt_01".to_owned(),
                processed_at: None,
                kind: OutboundKind::SessionStatusRunning {},
            },
            Event {
                id: "sevt_02".to_owned(),
                processed_at: None,
                kind: OutboundKind::SessionStatusIdle {
                    stop_reason: crate::types::StopReason::EndTurn,
                    stop_details: None,
                },
            },
            Event {
                id: "sevt_03".to_owned(),
                processed_at: None,
                kind: OutboundKind::SessionStatusRunning {},
            },
        ];
        assert_eq!(snapshot_resume_index(&events, None), 0);
        assert_eq!(snapshot_resume_index(&events, Some("sevt_01")), 1);
        assert_eq!(snapshot_resume_index(&events, Some("sevt_02")), 2);
        assert_eq!(snapshot_resume_index(&events, Some("sevt_03")), 3);
        assert_eq!(snapshot_resume_index(&events, Some("sevt_unknown")), 0);
    }
}
