// @formal entrypoint session_run.execution_requires_dispatch_work_and_realization_owner
// @formal entrypoint session_work.only_a_claimed_nonterminal_run_may_revive_stopped_work
// @formal entrypoint session_work.terminal_control_waives_only_unacquirable_work_of_a_terminal_session
// @formal entrypoint session_work.terminal_cleanup_lease_outlives_only_retired_work_of_a_terminal_session
//! Session-owned Worker assignment lease and admission decisions.
use crate::SessionWorkGrant;
use awaken_lease_contract::fence::TenureScope;
use awaken_session_types::SessionId;
use awaken_session_types::SessionWorkRowState;
/// The lease family of Session Work: which Work item binds which Session in
/// which Environment (the subject), held by one execution owner.
///
/// A receipt or lease compared without the Work item or Environment could be
/// satisfied by another Work item of the same Session; the subject carries all
/// three so that can never happen. Consumers: [`SessionWorkGrant`] and
/// the Session application authority receipt.
#[derive(Debug)]
pub(crate) struct SessionWork;

impl TenureScope for SessionWork {
    /// `(work_id, environment_id, session_id)`.
    type Subject = (String, String, SessionId);
    /// The exact authenticated execution owner. For a registered Worker this is
    /// its incarnation-qualified lease owner, not the reusable display id.
    type Holder = String;
}

/// One-byte distinguishable spellings of a Work lease coordinate. Effect
/// authority proofs vary the owner through this fixture; receipt minting uses
/// its exact owned row. All values enter through the production lease adapter.
/// Receipt and effect-policy harnesses share this sample builder; neither
/// copy nor fixture data grants authority independently of the original port.
#[cfg(test)]
pub(super) fn proof_representative_lease(
    session: bool,
    owner: bool,
    work: bool,
    environment: bool,
    epoch: bool,
    expiry: bool,
) -> SessionWorkGrant {
    awaken_session_types::SessionWorkLease::from_persisted(
        if work { "k" } else { "K" },
        if environment { "e" } else { "E" },
        SessionId::from(if session { "s" } else { "S" }),
        if owner { "w" } else { "W" },
        if epoch { 1 } else { 2 },
        if expiry { 10 } else { 20 },
    )
    .map(SessionWorkGrant::from_transfer)
    .expect("representative epochs are nonzero")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionWorkOwnership {
    NotRequired,
    Unowned,
    Leased(SessionWorkGrant),
}

#[derive(Clone, Copy)]
enum SessionWorkEffectAuthority {
    NotRequired,
    Unowned,
    Leased,
}

const fn session_work_effect_policy(
    authority: SessionWorkEffectAuthority,
    owner_matches: bool,
) -> bool {
    match authority {
        SessionWorkEffectAuthority::NotRequired => true,
        SessionWorkEffectAuthority::Unowned => false,
        SessionWorkEffectAuthority::Leased => owner_matches,
    }
}

impl SessionWorkOwnership {
    /// Whether this observed Work authority permits the authenticated Worker
    /// to enter or renew Session realization effects.
    #[must_use]
    pub fn permits_effect_for(&self, worker_owner: &str) -> bool {
        let (authority, owner_matches) = match self {
            Self::NotRequired => (SessionWorkEffectAuthority::NotRequired, false),
            Self::Unowned => (SessionWorkEffectAuthority::Unowned, false),
            Self::Leased(lease) => (
                SessionWorkEffectAuthority::Leased,
                lease.owner() == worker_owner,
            ),
        };
        session_work_effect_policy(authority, owner_matches)
    }
}

/// Cause authorizing a private registered Worker to acquire Session Work.
/// A live claimed Run may repair a stopped Work projection after an admission /
/// predecessor-retirement race. A claimed Run-free preparation is the root's
/// own durable obligation handed to exactly one Ready Worker: it may take the
/// Session's already-dispatched Work, but it cannot revive stopped Work.
/// Realization renewal carries no driving event and may only renew a live Work
/// lease held by that Worker. A realization lease renewal is the one cause
/// that is not an Environment effect: it extends the lease alone, so the
/// Session application may waive the Work for a root whose idle source must
/// outlive it until its checkpoint.
///
/// Terminal control is the claim of a Dispatch row whose durable cancellation
/// already turned it into control only: the Worker builds a commit-boundary
/// cancellation Worker and never realizes the Session, so the claim performs
/// no Environment effect. A terminal Session's Work is stopped and can never be
/// revived, so before this cause such a row could never be claimed or settled
/// and its Session's terminal cleanup waited on it forever.
/// `ClaimedTerminalControl` is the claim-time cause and takes acquirable Work
/// exactly as a claimed Run does; `TerminalControlRenewal` re-observes that
/// claim's receipt and, like realization renewal, never takes Work. On a live
/// Session both resolve to their ordinary cause ([`Self::for_session`]) and
/// behave exactly like it, so a live Session's cancelled row still revives its
/// stopped Work as a claimed Run does. On a terminal Session neither revives:
/// they either keep an acquirable lease or, only when the Work row is retired,
/// hold `NotRequired` Work ([`terminal_control_waives_session_work`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionWorkAcquisition {
    ClaimedRun,
    ClaimedTerminalControl,
    ClaimedPreparation,
    RealizationRenewal,
    TerminalControlRenewal,
    RealizationLeaseRenewal,
}

impl SessionWorkAcquisition {
    /// The claim-time cause of one claimed Dispatch row, selected by that row's
    /// durable cancellation fact as the Dispatch store returned it.
    #[must_use]
    pub const fn for_claimed_dispatch(cancellation_requested: bool) -> Self {
        if cancellation_requested {
            Self::ClaimedTerminalControl
        } else {
            Self::ClaimedRun
        }
    }

    /// The cause re-observing a claimed row's receipt before a recovery read or
    /// a commit under that claim. Realization (resume) keeps
    /// [`Self::RealizationRenewal`]: terminal control never realizes a Session.
    #[must_use]
    pub const fn for_claimed_dispatch_recheck(cancellation_requested: bool) -> Self {
        if cancellation_requested {
            Self::TerminalControlRenewal
        } else {
            Self::RealizationRenewal
        }
    }

    /// Resolve this cause against the Session store's authoritative terminality.
    /// Terminal control is distinct only for a terminal Session; for a live
    /// Session it is exactly the ordinary cause it replaced.
    #[must_use]
    pub const fn for_session(self, session_is_terminal: bool) -> Self {
        match self {
            Self::ClaimedTerminalControl if !session_is_terminal => Self::ClaimedRun,
            Self::TerminalControlRenewal if !session_is_terminal => Self::RealizationRenewal,
            other => other,
        }
    }

    /// Whether this cause may take dispatched Work it does not already hold.
    /// Renewal never takes Work: a released Session's queued item belongs to
    /// the next claimed Run or preparation, not to the previous holder.
    #[must_use]
    pub const fn may_take_dispatched_work(self) -> bool {
        !matches!(
            self,
            Self::RealizationRenewal | Self::TerminalControlRenewal | Self::RealizationLeaseRenewal
        )
    }

    /// Whether this cause is the realization lease renewal alone, which
    /// performs no Environment effect.
    #[must_use]
    pub const fn renews_lease_only(self) -> bool {
        matches!(self, Self::RealizationLeaseRenewal)
    }
}

/// Whether an absent Session Work lease may be repaired through the canonical
/// wake path. A live claimed Run is the only durable intent that can authorize
/// revival; renewal, terminal control and terminal Session observations must
/// remain inert.
#[must_use]
pub const fn session_work_revival_is_authorized(
    acquisition: SessionWorkAcquisition,
    session_is_terminal: bool,
    lease_was_acquired: bool,
) -> bool {
    !lease_was_acquired
        && !session_is_terminal
        && matches!(acquisition, SessionWorkAcquisition::ClaimedRun)
}

/// Whether a terminal-control cause holds `NotRequired` Work authority. Every
/// fact must hold: the cause (already resolved by
/// [`SessionWorkAcquisition::for_session`]) is terminal control, the Session
/// store reads the Session as terminal, no Work lease could be acquired or
/// renewed, and the Work row is retired. A stopping, capacity-blocked or held
/// row keeps today's refusal, so no second Worker escapes the Work lease
/// serialisation behind its current holder.
#[must_use]
pub const fn terminal_control_waives_session_work(
    acquisition: SessionWorkAcquisition,
    session_is_terminal: bool,
    lease_was_acquired: bool,
    work: SessionWorkRowState,
) -> bool {
    !lease_was_acquired
        && session_is_terminal
        && matches!(work, SessionWorkRowState::Retired)
        && matches!(
            acquisition,
            SessionWorkAcquisition::ClaimedTerminalControl
                | SessionWorkAcquisition::TerminalControlRenewal
        )
}

/// Whether the waiver depends on reading the Work row at all. Callers read the
/// row only then, so every other cause keeps today's store traffic.
#[must_use]
pub const fn terminal_control_needs_work_row(
    acquisition: SessionWorkAcquisition,
    session_is_terminal: bool,
    lease_was_acquired: bool,
) -> bool {
    terminal_control_waives_session_work(
        acquisition,
        session_is_terminal,
        lease_was_acquired,
        SessionWorkRowState::Retired,
    )
}

/// Whether a realization lease-only renewal holds `NotRequired` Work for a
/// terminal Session whose cleanup still runs. Every fact must hold: the cause
/// renews the lease alone, the Session is terminal with cleanup pending, no
/// Work lease could be renewed, and the Work row is retired. Revoking the
/// lease instead would close the generation the cold cleanup claim keeps
/// returning until it lapses. Queued, stopping or held Work keeps the refusal.
#[must_use]
pub const fn terminal_cleanup_lease_outlives_session_work(
    acquisition: SessionWorkAcquisition,
    terminal_cleanup_pending: bool,
    lease_was_renewed: bool,
    work: SessionWorkRowState,
) -> bool {
    !lease_was_renewed
        && terminal_cleanup_pending
        && matches!(work, SessionWorkRowState::Retired)
        && matches!(acquisition, SessionWorkAcquisition::RealizationLeaseRenewal)
}

/// Whether [`terminal_cleanup_lease_outlives_session_work`] depends on reading
/// the Work row; every other renewal keeps today's store traffic.
#[must_use]
pub const fn terminal_cleanup_lease_needs_work_row(
    acquisition: SessionWorkAcquisition,
    terminal_cleanup_pending: bool,
    lease_was_renewed: bool,
) -> bool {
    terminal_cleanup_lease_outlives_session_work(
        acquisition,
        terminal_cleanup_pending,
        lease_was_renewed,
        SessionWorkRowState::Retired,
    )
}

#[cfg(test)]
mod exhaustive {
    use super::*;

    const EVERY_ACQUISITION: [SessionWorkAcquisition; 6] = [
        SessionWorkAcquisition::ClaimedRun,
        SessionWorkAcquisition::ClaimedTerminalControl,
        SessionWorkAcquisition::ClaimedPreparation,
        SessionWorkAcquisition::RealizationRenewal,
        SessionWorkAcquisition::TerminalControlRenewal,
        SessionWorkAcquisition::RealizationLeaseRenewal,
    ];

    const fn listed_acquisition(acquisition: SessionWorkAcquisition) -> usize {
        match acquisition {
            SessionWorkAcquisition::ClaimedRun => 0,
            SessionWorkAcquisition::ClaimedTerminalControl => 1,
            SessionWorkAcquisition::ClaimedPreparation => 2,
            SessionWorkAcquisition::RealizationRenewal => 3,
            SessionWorkAcquisition::TerminalControlRenewal => 4,
            SessionWorkAcquisition::RealizationLeaseRenewal => 5,
        }
    }

    #[test]
    fn only_renewal_is_refused_dispatched_work() {
        // Cause/effect decision table: C1 a claimed Run; C2 a claimed
        // terminal-control row; C3 a claimed Run-free preparation; C4 a
        // realization renewal; C5 a terminal-control receipt re-observation;
        // C6 a realization lease renewal. E1 may take the Session's dispatched
        // (queued) Work; E2 may only renew a lease it already holds; E3
        // performs no Environment effect (the lease alone). Rules: R1=C1=>E1;
        // R2=C2=>E1; R3=C3=>E1; R4=C4=>E2; R5=C5=>E2; R6=C6=>E2+E3.
        for (rule, acquisition, takes, lease_only) in [
            ("R1", SessionWorkAcquisition::ClaimedRun, true, false),
            (
                "R2",
                SessionWorkAcquisition::ClaimedTerminalControl,
                true,
                false,
            ),
            (
                "R3",
                SessionWorkAcquisition::ClaimedPreparation,
                true,
                false,
            ),
            (
                "R4",
                SessionWorkAcquisition::RealizationRenewal,
                false,
                false,
            ),
            (
                "R5",
                SessionWorkAcquisition::TerminalControlRenewal,
                false,
                false,
            ),
            (
                "R6",
                SessionWorkAcquisition::RealizationLeaseRenewal,
                false,
                true,
            ),
        ] {
            assert_eq!(acquisition.may_take_dispatched_work(), takes, "{rule}");
            assert_eq!(acquisition.renews_lease_only(), lease_only, "{rule}");
        }
        assert_eq!(EVERY_ACQUISITION.len(), 6);
    }

    #[test]
    fn every_acquisition_is_listed() {
        for (index, acquisition) in EVERY_ACQUISITION.into_iter().enumerate() {
            assert_eq!(listed_acquisition(acquisition), index);
        }
    }

    /// @exhaustive SessionWorkAcquisition(6) x bool(2) x bool(2) = 24
    /// @obligation session_work.only_a_claimed_nonterminal_run_may_revive_stopped_work
    #[test]
    fn stopped_session_work_is_revived_only_by_a_claimed_nonterminal_run() {
        // The raw rule: only the ClaimedRun cause revives. Terminal control
        // reaches revival only after `for_session` resolved it to ClaimedRun on
        // a live Session; the composed table below proves that behaviour.
        let mut cases = 0;
        for acquisition in EVERY_ACQUISITION {
            let claimed_run = acquisition == SessionWorkAcquisition::ClaimedRun;
            for session_is_terminal in [false, true] {
                for lease_was_acquired in [false, true] {
                    assert_eq!(
                        session_work_revival_is_authorized(
                            acquisition,
                            session_is_terminal,
                            lease_was_acquired,
                        ),
                        claimed_run && !session_is_terminal && !lease_was_acquired
                    );
                    cases += 1;
                }
            }
        }
        assert_eq!(cases, 24);
    }

    const EVERY_WORK_ROW: [SessionWorkRowState; 4] = [
        SessionWorkRowState::Retired,
        SessionWorkRowState::Stopping,
        SessionWorkRowState::Queued,
        SessionWorkRowState::Held,
    ];

    /// @exhaustive SessionWorkAcquisition(6) x bool(2) x bool(2) x SessionWorkRowState(4) = 96
    /// @obligation session_work.terminal_control_waives_only_unacquirable_work_of_a_terminal_session
    #[test]
    fn terminal_control_waives_only_the_unacquirable_work_of_a_terminal_session() {
        // The composed production decision: the application first resolves the
        // requested cause with `for_session`, then evaluates the waiver and
        // revival on that resolved cause.
        // Causes: C1 the requested cause (6); C2 the Session store reads the
        // Session as terminal; C3 a Work lease was acquired or renewed; C4 the
        // Work row after a refused acquisition: retired (stopped/absent),
        // stopping, queued but capacity-blocked, or held by another owner.
        // Effects: E1 the applied cause; E2 NotRequired Work (waiver); E3
        // revival of stopped Work; E4 the ordinary outcome (lease or refusal).
        // | Rule | C1                     | C2 | C3 | C4               | Effect                       |
        // | T1   | ClaimedTerminalControl | F  | F  | any              | E1 = ClaimedRun, E3          |
        // | T2   | ClaimedTerminalControl | F  | T  | any              | E1 = ClaimedRun, E4 (lease)  |
        // | T3   | TerminalControlRenewal | F  | -  | any              | E1 = RealizationRenewal, E4  |
        // | T4   | terminal control       | T  | F  | retired          | E2                           |
        // | T5   | terminal control       | T  | F  | stopping         | E4 (refusal, serialised)     |
        // | T6   | terminal control       | T  | F  | queued/cap-busy  | E4 (refusal, serialised)     |
        // | T7   | terminal control       | T  | F  | held             | E4 (refusal)                 |
        // | T8   | terminal control       | T  | T  | any              | E4 (keep the exact lease)    |
        // | T9   | ClaimedRun             | F  | F  | any              | E3                           |
        // | T10  | any other cause        | -  | -  | any              | never E2; E3 only as T9      |
        let mut cases = 0;
        for requested in EVERY_ACQUISITION {
            let control = matches!(
                requested,
                SessionWorkAcquisition::ClaimedTerminalControl
                    | SessionWorkAcquisition::TerminalControlRenewal
            );
            let claims_like_a_run = matches!(
                requested,
                SessionWorkAcquisition::ClaimedRun | SessionWorkAcquisition::ClaimedTerminalControl
            );
            for session_is_terminal in [false, true] {
                let applied = requested.for_session(session_is_terminal);
                let expected_applied = match (requested, session_is_terminal) {
                    (SessionWorkAcquisition::ClaimedTerminalControl, false) => {
                        SessionWorkAcquisition::ClaimedRun
                    }
                    (SessionWorkAcquisition::TerminalControlRenewal, false) => {
                        SessionWorkAcquisition::RealizationRenewal
                    }
                    (other, _) => other,
                };
                assert_eq!(applied, expected_applied, "E1 {requested:?}");
                assert_eq!(
                    applied.may_take_dispatched_work(),
                    requested.may_take_dispatched_work(),
                    "resolution never changes whether a cause takes Work"
                );
                for lease_was_acquired in [false, true] {
                    assert_eq!(
                        terminal_control_needs_work_row(
                            applied,
                            session_is_terminal,
                            lease_was_acquired,
                        ),
                        control && session_is_terminal && !lease_was_acquired,
                        "the Work row is read only where it can decide"
                    );
                    let revived = session_work_revival_is_authorized(
                        applied,
                        session_is_terminal,
                        lease_was_acquired,
                    );
                    assert_eq!(
                        revived,
                        claims_like_a_run && !session_is_terminal && !lease_was_acquired,
                        "T1/T9/T10 composed revival for {requested:?} terminal={session_is_terminal} acquired={lease_was_acquired}"
                    );
                    for work in EVERY_WORK_ROW {
                        let waived = terminal_control_waives_session_work(
                            applied,
                            session_is_terminal,
                            lease_was_acquired,
                            work,
                        );
                        assert_eq!(
                            waived,
                            control
                                && session_is_terminal
                                && !lease_was_acquired
                                && work == SessionWorkRowState::Retired,
                            "T4-T8/T10 {requested:?} terminal={session_is_terminal} acquired={lease_was_acquired} {work:?}"
                        );
                        if waived {
                            assert!(
                                session_is_terminal && !revived,
                                "a waiver exists only for a terminal Session, which never revives"
                            );
                        }
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 96);
    }

    /// @exhaustive bool(2) = 2
    /// @obligation session_work.terminal_control_waives_only_unacquirable_work_of_a_terminal_session
    #[test]
    fn only_a_cancelled_dispatch_row_selects_terminal_control() {
        // C1 the claimed row's durable cancellation fact. R1 cancelled ->
        // claim ClaimedTerminalControl, re-observe TerminalControlRenewal;
        // R2 otherwise -> today's ClaimedRun / RealizationRenewal.
        for cancellation_requested in [false, true] {
            assert_eq!(
                SessionWorkAcquisition::for_claimed_dispatch(cancellation_requested),
                if cancellation_requested {
                    SessionWorkAcquisition::ClaimedTerminalControl
                } else {
                    SessionWorkAcquisition::ClaimedRun
                }
            );
            assert_eq!(
                SessionWorkAcquisition::for_claimed_dispatch_recheck(cancellation_requested),
                if cancellation_requested {
                    SessionWorkAcquisition::TerminalControlRenewal
                } else {
                    SessionWorkAcquisition::RealizationRenewal
                }
            );
        }
    }

    /// @exhaustive bool(2) = 2
    /// @obligation session_run.execution_requires_dispatch_work_and_realization_owner
    #[test]
    fn session_work_effect_requires_not_required_scope_or_exact_owner() {
        // Every closed observed Work-authority class crossed with an exact and
        // a foreign owner spelling, entered through the production wrapper so
        // the owner fact is the one the code derives.
        for owner_matches in [false, true] {
            let leased = SessionWorkOwnership::Leased(proof_representative_lease(
                true,
                owner_matches,
                true,
                true,
                true,
                true,
            ));
            assert_eq!(
                leased.permits_effect_for("w"),
                owner_matches,
                "a lease permits effects only for its exact current owner"
            );
            assert!(SessionWorkOwnership::NotRequired.permits_effect_for("w"));
            assert!(!SessionWorkOwnership::Unowned.permits_effect_for("w"));
        }
    }

    /// @exhaustive SessionWorkAcquisition(6) x bool(2) x bool(2) x SessionWorkRowState(4) = 96
    /// @obligation session_work.terminal_cleanup_lease_outlives_only_retired_work_of_a_terminal_session
    #[test]
    fn terminal_cleanup_keeps_its_lease_only_over_retired_work() {
        // Causes: C1 the cause (6); C2 the Session is terminal with cleanup
        // pending; C3 a Work lease was renewed; C4 the Work row.
        // | Rule | C1                      | C2 | C3 | C4       | Effect                     |
        // | W1   | RealizationLeaseRenewal | T  | F  | retired  | NotRequired (keep lease)   |
        // | W2   | RealizationLeaseRenewal | T  | F  | stopping | refusal (serialised)       |
        // | W3   | RealizationLeaseRenewal | T  | F  | queued   | refusal                    |
        // | W4   | RealizationLeaseRenewal | T  | F  | held     | refusal (another holder)   |
        // | W5   | RealizationLeaseRenewal | T  | T  | any      | the renewed lease          |
        // | W6   | RealizationLeaseRenewal | F  | -  | any      | refusal (cleanup done/live)|
        // | W7   | any other cause         | -  | -  | any      | never waived here          |
        let mut cases = 0;
        for acquisition in EVERY_ACQUISITION {
            for pending in [false, true] {
                for renewed in [false, true] {
                    for work in EVERY_WORK_ROW {
                        let expected = acquisition
                            == SessionWorkAcquisition::RealizationLeaseRenewal
                            && pending
                            && !renewed
                            && work == SessionWorkRowState::Retired;
                        assert_eq!(
                            terminal_cleanup_lease_outlives_session_work(
                                acquisition,
                                pending,
                                renewed,
                                work
                            ),
                            expected,
                            "{acquisition:?} pending={pending} renewed={renewed} {work:?}"
                        );
                        assert_eq!(
                            terminal_cleanup_lease_needs_work_row(acquisition, pending, renewed),
                            acquisition == SessionWorkAcquisition::RealizationLeaseRenewal
                                && pending
                                && !renewed
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 96);
    }
}
