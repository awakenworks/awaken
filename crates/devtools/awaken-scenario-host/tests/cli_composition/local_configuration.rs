//! Ordinary and cancelled local configuration updates share the real CLI fixture.
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use awaken_runtime_contract::runs::RunError;
use awaken_session_contract::{
    SessionEnvironmentEffectAuthorization, SessionEnvironmentEffectIntent,
    SessionEnvironmentEffectKind, SessionEnvironmentReceipt, SessionEnvironmentState,
};
use awaken_session_execution_contract::SessionEnvironmentBindingSink;
use awaken_session_realization::environment_holding::EnvironmentHolding;
use awaken_session_realization::session_realizations::SessionRealizations;
use awaken_session_realization::worker_projection::SessionProjectionExecution as _;
use awaken_session_types::SessionId;
use tokio::sync::oneshot;

#[path = "local_configuration/fixture.rs"]
mod fixture;
use fixture::{LocalConfiguration, WAIT};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn idle_configuration_update_after_an_optional_completed_local_run() {
    // Cause/effect graph: C1 the real local composition creates a Native
    // OnToolUse Session without MCP; C2 an optional ordinary owner-scoped Run
    // naturally ends through its original pool without tools; C3 the root is
    // Idle and unmaterialized; C4 ordinary public replacement adds uncached
    // stdio MCP. D1=C1+!C2+C3+C4 and D2=C1+C2+C3+C4 both require real binding
    // and exact Active/publication ACK, while the old task stays settled.
    // D1 is the fixture control: its failure cannot qualify a D2 defect.
    // No root, claim, lease, Environment or completion state is injected.
    for completed_run in [false, true] {
        let fixture = LocalConfiguration::new(
            &format!("local-config-update-{}", u8::from(completed_run)),
            completed_run,
        )
        .await;
        let outcome = fixture
            .assembled
            .state
            .sessions
            .update_commands()
            .update_session(&fixture.session_id, fixture.update_command())
            .await;
        let after = fixture.root().await;
        assert!(
            outcome.is_ok(),
            "R{} normal configuration update (binding_committed={}): {:?}",
            if completed_run { 2 } else { 1 },
            after.environment.binding().is_some(),
            outcome.as_ref().err().map(ToString::to_string)
        );
        LocalConfiguration::assert_acknowledged(&after);
        fixture.assert_previous_dispatch_unchanged().await;
        fixture.drain().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_configuration_waiter_keeps_the_original_preparation_and_recovers() {
    // C/E extension of D1/D2 above: C5 the ORIGINAL BindingSink.persist has
    // returned a successful real root CAS, but its forwarding return is gated;
    // C6 the ordinary update waiter is aborted and its cancellation joined;
    // C7 the same original root/generation stays live; C8 the gate releases.
    // D3=C1+C2+C3+C4+C5+C6+C7+C8 => the real binding survives; original child
    // completion is observed independently of its waiter; it cannot use the
    // settled task's cache; original recovery ACKs the SAME MCP generation.
    // Replaying recovery must retain the same physical binding and MCP process,
    // not issue a second creation effect. An owned child failure is recorded
    // before recovery and cannot be hidden by a later successful recovery.
    // Phase/global driver are diagnostics only: explicit captured publication
    // context may legitimately permit their release. This covers POST-CAS
    // cancellation, not cancellation before the child's first poll or HTTP
    // disconnect. Existing owner tests retain stale/replacement/drain coverage.
    let fixture = LocalConfiguration::new("local-config-update-cancelled", true).await;
    let sessions = fixture.assembled.host.run_assembly().sessions();
    let environments = fixture
        .assembled
        .host
        .run_assembly()
        .realization_executor()
        .environments();
    let original = fixture.assembled.state.sessions.environment_binding_sink();
    assert!(
        Arc::ptr_eq(
            &environments
                .environment_binding_sink()
                .expect("original sink"),
            &original,
        ),
        "D3 observes the same selected application CAS sink"
    );
    let (entered, committed) = oneshot::channel();
    let (release, resume) = oneshot::channel();
    let sink = Arc::new(PostPersistSink {
        original: original.clone(),
        session_id: fixture.session_id.clone(),
        gate: Mutex::new(Some((entered, resume))),
        receipts: Mutex::new(Vec::new()),
    });
    // This is the existing explicit test-support replacement. It adds no grant
    // or owner; Drop restores the exact original sink. The wrapper owns neither
    // a Host nor RunAssembly (and thus cannot create a back-reference cycle).
    environments.install_environment_binding_sink(sink.clone());
    let restore = RestoreSink {
        environments,
        original,
    };
    let updates = fixture.assembled.state.sessions.update_commands();
    let session_id = fixture.session_id.clone();
    let command = fixture.update_command();
    let waiter = tokio::spawn(async move { updates.update_session(&session_id, command).await });
    let cut = tokio::time::timeout(WAIT, committed)
        .await
        .expect("D3 original persist reached the post-real-CAS cut")
        .expect("D3 original persist succeeded before the gate");
    let at_cut = fixture.root().await;
    assert_eq!(cut.receipt.session_id, fixture.session_id);
    assert!(matches!(
        cut.receipt.kind,
        SessionEnvironmentEffectKind::Create
    ));
    assert!(
        at_cut.environment.binding() == cut.state.binding()
            && at_cut.environment.generation() == cut.state.generation(),
        "D3 the observed binding/generation comes from the real committed root"
    );
    assert_eq!(at_cut.mcp.attachments.len(), 1);
    let attachment = at_cut.mcp.attachments[0].generation.clone();
    let (request, allocation, activity) = sessions
        .read_realization(fixture.session_id.as_str(), |slot| {
            let selected = slot
                .staging()
                .mcp
                .select_projections_for_drain()
                .into_iter()
                .find(|entry| entry.request.name == "local-update")
                .expect("D3 the original preparation is installed before I/O");
            (
                selected.request,
                selected.drain,
                selected.staging.expect("D3 original preparation activity"),
            )
        })
        .unwrap()
        .expect("D3 the original installed Session");
    assert_eq!(request.generation.generation(), &attachment);
    waiter.abort();
    assert!(
        waiter
            .await
            .expect_err("D3 waiter must actually cancel")
            .is_cancelled(),
        "D3 cancellation is distinct from original child completion"
    );
    let diagnostics = sessions
        .modify_session(fixture.session_id.as_str(), |slot| {
            (
                slot.realization.execution().phase.try_lock().is_err(),
                slot.realization.execution().driver.is_some(),
                slot.driving_dispatch_claim().is_some(),
            )
        })
        .unwrap()
        .expect("D3 diagnostic read of the original Session");
    eprintln!(
        "local cancelled configuration: phase_held={}, driver_present={}, selected_task_present={}",
        diagnostics.0, diagnostics.1, diagnostics.2
    );
    // Dropping this sender on an earlier assertion failure also releases the
    // receiver, so the test never leaves original preparation stuck on its gate.
    let _ = release.send(());
    tokio::time::timeout(WAIT, activity.wait())
        .await
        .expect("D3 the original child preparation actually completes");
    let staged = StageObservation::read(&sessions, &fixture.session_id);
    eprintln!(
        "local cancelled preparation: retained={}, state={}, wiring={}, process={}",
        staged.is_some(),
        staged
            .as_ref()
            .map_or("cleared", |entry| entry.state.as_str()),
        staged.as_ref().is_some_and(|entry| entry.wiring),
        staged.as_ref().is_some_and(|entry| entry.process.is_some()),
    );
    let before_recovery = fixture.root().await;
    let recovery = tokio::time::timeout(
        WAIT,
        fixture
            .assembled
            .state
            .sessions
            .realizations()
            .realize_session(&fixture.session_id),
    )
    .await
    .expect("D3 original recovery completes without a retained-owner deadlock");
    let after = fixture.root().await;
    let active = StageObservation::read(&sessions, &fixture.session_id);
    let creations: BTreeSet<_> = sink
        .receipts
        .lock()
        .unwrap()
        .iter()
        .filter(|receipt| {
            matches!(
                receipt.kind,
                SessionEnvironmentEffectKind::Create | SessionEnvironmentEffectKind::Rebuild { .. }
            )
        })
        .map(|receipt| receipt.effect_id.clone())
        .collect();
    drop(restore);
    fixture.assert_previous_dispatch_unchanged().await;
    fixture.drain().await;

    // Assert only after the real child and original recovery have been observed.
    // Wiring/process plus completed activity prove preparation, independently
    // of its diagnostic Debug state; durable ACK is verified separately below.
    let staged = staged.expect("D3 original child must retain its real staged outcome");
    assert!(
        staged.wiring && staged.process.is_some() && !staged.preparing,
        "D3 an owned child failure cannot be replaced by recovery success"
    );
    assert_eq!(staged.request.generation.generation(), &attachment);
    assert_eq!(staged.request.realization_id, request.realization_id);
    assert!(
        Arc::ptr_eq(&staged.allocation, &allocation),
        "D3 original preparation allocation"
    );
    assert!(
        !before_recovery.mcp.attachments[0].publication_acknowledged,
        "D3 child staging is not the dropped driver's publication ACK"
    );
    assert!(
        recovery.is_ok(),
        "D3 original same-root recovery: {:?}",
        recovery.as_ref().err().map(ToString::to_string)
    );
    assert_eq!(after.session_id, fixture.session_id);
    LocalConfiguration::assert_acknowledged(&after);
    assert_eq!(after.mcp.attachments[0].generation, attachment);
    assert!(
        after.environment.binding() == cut.state.binding()
            && after.environment.generation() == cut.state.generation(),
        "D3 recovery preserves the original physical Environment identity"
    );
    let active = active.expect("D3 actual installed active MCP generation");
    assert!(
        Arc::ptr_eq(&active.allocation, &staged.allocation),
        "D3 original generation allocation"
    );
    assert_eq!(
        active.process, staged.process,
        "D3 recovery does not spawn another MCP process"
    );
    assert_eq!(
        creations.len(),
        1,
        "D3 no second Environment create/rebuild effect"
    );
}

struct CommittedCut {
    receipt: SessionEnvironmentReceipt,
    state: SessionEnvironmentState,
}

type PersistGate = (oneshot::Sender<CommittedCut>, oneshot::Receiver<()>);

struct PostPersistSink {
    original: Arc<dyn SessionEnvironmentBindingSink>,
    session_id: SessionId,
    gate: Mutex<Option<PersistGate>>,
    receipts: Mutex<Vec<SessionEnvironmentReceipt>>,
}

#[async_trait::async_trait]
impl SessionEnvironmentBindingSink for PostPersistSink {
    async fn authorize(
        &self,
        intent: &SessionEnvironmentEffectIntent,
    ) -> Result<SessionEnvironmentEffectAuthorization, RunError> {
        self.original.authorize(intent).await
    }

    async fn persist(
        &self,
        receipt: SessionEnvironmentReceipt,
    ) -> Result<SessionEnvironmentState, RunError> {
        let state = self.original.persist(receipt.clone()).await?;
        self.receipts.lock().unwrap().push(receipt.clone());
        let gate = if receipt.session_id == self.session_id {
            self.gate.lock().unwrap().take()
        } else {
            None
        };
        if let Some((entered, resume)) = gate {
            let _ = entered.send(CommittedCut {
                receipt,
                state: state.clone(),
            });
            let _ = resume.await;
        }
        Ok(state)
    }
}

struct RestoreSink<'a> {
    environments: &'a EnvironmentHolding,
    original: Arc<dyn SessionEnvironmentBindingSink>,
}

impl Drop for RestoreSink<'_> {
    fn drop(&mut self) {
        self.environments
            .install_environment_binding_sink(self.original.clone());
    }
}

struct StageObservation {
    request: awaken_session_configuration_contract::mcp::StageMcpAttachment,
    allocation: Arc<tokio::sync::Mutex<()>>,
    process: Option<String>,
    wiring: bool,
    preparing: bool,
    state: String,
}

impl StageObservation {
    fn read(sessions: &SessionRealizations, session_id: &SessionId) -> Option<Self> {
        sessions
            .read_realization(session_id.as_str(), |slot| {
                slot.staging()
                    .mcp
                    .select_projections_for_drain()
                    .into_iter()
                    .find(|entry| entry.request.name == "local-update")
                    .map(|entry| Self {
                        request: entry.request,
                        allocation: entry.drain,
                        process: entry
                            .mcp_process
                            .as_ref()
                            .map(|process| process.id().to_owned()),
                        wiring: entry.native_wiring.is_some(),
                        preparing: entry.staging.is_some(),
                        state: format!("{:?}", entry.state),
                    })
            })
            .unwrap()
            .expect("D3 reads the original installed Session, never unavailable as absent")
    }
}
