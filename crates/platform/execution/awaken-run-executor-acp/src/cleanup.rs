// @formal entrypoint acp.process_cleanup_requires_observed_exit_and_retained_owner
//! Retain the current ACP process inside its original execution Future.
//! Dispatch owns durable occupancy; this scope owns only the existing handle
//! and duplex channel, including after a bounded cleanup attempt failed.

use super::{
    AcpError, AcpTurnQuiescenceReceipt, AgentChannelSource, AgentSession, OpenError, Supervisor,
};
use awaken_runtime_contract::activation::RunActivation;
use awaken_runtime_contract::runtime_context::{AttemptQuiescence, RuntimeRunContext};
use std::time::Duration;

/// Sealed local-only confirmation minted solely when an ACP subprocess paused
/// synchronously on an Awaken-owned MCP tool interception (never on external
/// cancellation or deadline expiry) and was cleanly reaped.
pub(super) struct OwnedToolInterceptionReceipt(pub(super) ());

/// Fail-closed RAII guard for one supervised opaque ACP turn.
///
/// Unless disarmed via [`confirm_stopped`](Self::confirm_stopped) with a
/// protocol-sealed [`AcpTurnQuiescenceReceipt`] (or the crate-private
/// synchronous Awaken-owned MCP interception receipt), dropping this guard —
/// whether on supervisor cancellation, interrupt, turn deadline, ownership loss,
/// `Indeterminate` continuation error, early `?`, or unwind — marks
/// [`AttemptQuiescence`] uncertain so the durable Dispatch physical slot stays
/// occupied.
///
/// ```compile_fail,E0308
/// use awaken_run_executor_acp::OpaqueTurnGuard;
/// use awaken_runtime_contract::runtime_context::AttemptQuiescence;
///
/// let quiescence = AttemptQuiescence::default();
/// let guard = OpaqueTurnGuard::enter(&quiescence);
/// guard.confirm_stopped(());
/// ```
///
/// ```compile_fail,E0423
/// use awaken_protocol_acp::AcpTurnQuiescenceReceipt;
/// use awaken_run_executor_acp::OpaqueTurnGuard;
/// use awaken_runtime_contract::runtime_context::AttemptQuiescence;
///
/// let quiescence = AttemptQuiescence::default();
/// let guard = OpaqueTurnGuard::enter(&quiescence);
/// guard.confirm_stopped(AcpTurnQuiescenceReceipt(()));
/// ```
#[must_use = "dropping OpaqueTurnGuard without confirm_stopped marks physical quiescence uncertain"]
pub struct OpaqueTurnGuard<'a> {
    quiescence: &'a AttemptQuiescence,
    confirmed: bool,
}

impl<'a> OpaqueTurnGuard<'a> {
    /// Enter an opaque ACP turn guarded fail-closed until explicitly confirmed.
    pub fn enter(quiescence: &'a AttemptQuiescence) -> Self {
        Self {
            quiescence,
            confirmed: false,
        }
    }

    /// Disarm the uncertainty latch using a protocol-sealed
    /// [`AcpTurnQuiescenceReceipt`].
    pub fn confirm_stopped(mut self, _receipt: AcpTurnQuiescenceReceipt) {
        self.confirmed = true;
    }

    /// Disarm the uncertainty latch after a synchronous Awaken-owned MCP tool
    /// interception with clean local process reap.
    pub(super) fn confirm_owned_tool_interception(
        mut self,
        _receipt: OwnedToolInterceptionReceipt,
    ) {
        self.confirmed = true;
    }
}

impl Drop for OpaqueTurnGuard<'_> {
    fn drop(&mut self) {
        if !self.confirmed {
            self.quiescence.mark_uncertain();
        }
    }
}

/// Proof that a channel open was reached through [`open_session`], the one door
/// that wraps the launch in the attempt's canonical return observer.
///
/// The tuple field is private, so the only expression anywhere that can build a
/// door is the one inside [`open_session`] below. That is what turns "call
/// `open` only through the cleanup door" from a comment into a rule: an
/// implementor of [`AgentChannelSource`] can receive a door and forward it to an
/// inner source, and nobody else can conjure one.
///
/// ```compile_fail,E0423
/// use awaken_run_executor_acp::ChannelOpenDoor;
///
/// let _ = ChannelOpenDoor(());
/// ```
#[derive(Debug)]
pub struct ChannelOpenDoor(());

/// Open one agent channel. **The only caller of [`AgentChannelSource::open`].**
///
/// `open` crosses the provider launch boundary. A cancelled caller can drop that
/// Future after the provider started a process but before its handle reached
/// `CleanupScope`, so the launch must be wrapped in the attempt's canonical
/// return observer for such a lost launch observer to permanently veto an ACK.
/// A second caller that skipped the observer would strand exactly that process,
/// which is why the door above makes a second caller unwritable rather than
/// merely discouraged.
pub async fn open_session(
    source: &dyn AgentChannelSource,
    activation: &RunActivation,
    context: &RuntimeRunContext,
) -> std::result::Result<AgentSession, OpenError> {
    // Normal return transfers the typed owner to the scope below.
    context
        .physical_quiescence
        .observe_return(source.open(activation, context, ChannelOpenDoor(())))
        .await
}

/// Bind-on-Open production launcher: pairs every newly opened [`AgentSession`]
/// with an armed [`OpaqueTurnGuard`] at the exact instant the channel opens so
/// no executor launch/relaunch path can forget to guard ownership-loss or
/// cancellation windows before `supervise_with_config`.
pub(crate) async fn open_guarded_session<'a>(
    source: &dyn AgentChannelSource,
    activation: &RunActivation,
    context: &'a RuntimeRunContext,
) -> std::result::Result<(AgentSession, OpaqueTurnGuard<'a>), OpenError> {
    let session = open_session(source, activation, context).await?;
    Ok((
        session,
        OpaqueTurnGuard::enter(&context.physical_quiescence),
    ))
}

/// Reap the per-Step SDK process after any business outcome. A terminal frame
/// is not physical exit; a cleanup failure retains this same typed owner.
pub(super) async fn finish_step(
    session: &mut AgentSession,
    grace: Duration,
    outcome: std::result::Result<super::TerminationReason, AcpError>,
) -> (
    std::result::Result<super::TerminationReason, AcpError>,
    bool,
) {
    let started = awaken_time::mono::Stopwatch::start();
    let reaped =
        Supervisor::reap_after_terminal(session.channel.as_mut(), session.process.as_ref(), grace)
            .await;
    let complete = reaped.is_ok();
    tracing::info!(
        process_id = session.process.id(),
        elapsed_ms = started.elapsed().as_millis() as u64,
        complete,
        phase = "sdk_reap",
        "ACP Step cleanup observed"
    );
    (
        preserve_terminal_outcome(outcome, reaped, session.process.id()),
        complete,
    )
}

pub(super) fn preserve_terminal_outcome<T>(
    outcome: std::result::Result<T, AcpError>,
    cleanup: std::result::Result<bool, AcpError>,
    process_id: &str,
) -> std::result::Result<T, AcpError> {
    if let Err(cleanup_error) = cleanup {
        tracing::warn!(
            process_id,
            error = %cleanup_error,
            "ACP terminal process cleanup failed after the Step outcome was fixed"
        );
    }
    outcome
}

pub(super) struct CleanupScope {
    pub session: Option<AgentSession>,
    pub complete: bool,
    quiescence: AttemptQuiescence,
}

impl CleanupScope {
    pub(crate) fn new(quiescence: AttemptQuiescence) -> Self {
        Self {
            session: None,
            complete: true,
            quiescence,
        }
    }

    pub(crate) async fn finish(&mut self, grace: Duration) {
        while !self.complete {
            let session = self.session.as_mut().expect("pending ACP process");
            // Reuse the sole bounded TERM/KILL/drain policy. Only this same
            // handle can report exit. Retry observation/cleanup, never a prompt,
            // tool effect, new process, or a historical Dispatch transition.
            if Supervisor::reap_after_terminal(
                session.channel.as_mut(),
                session.process.as_ref(),
                grace,
            )
            .await
            .is_ok()
            {
                self.complete = true;
            } else {
                tokio::time::sleep(grace.clamp(Duration::from_millis(25), Duration::from_secs(1)))
                    .await;
            }
        }
    }
}

impl Drop for CleanupScope {
    fn drop(&mut self) {
        if !self.complete {
            // Owner abortion still loses the observation. This only adds a
            // veto; successful cleanup never clears another child's uncertainty.
            self.quiescence.mark_uncertain();
        }
    }
}
