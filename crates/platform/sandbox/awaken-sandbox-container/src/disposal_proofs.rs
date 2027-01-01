#[cfg(kani)]
/// @obligation sandbox.fail_closed_policy_never_downgrades
#[kani::proof]
fn disposal_quiescence_decision_never_livelocks_and_protects_secrets() {
    use crate::disposal::{DisposalQuiescenceDecision, disposal_quiescence_decision};

    let effect_fenced = kani::any::<bool>();
    let has_writable_secrets = kani::any::<bool>();
    let is_quiet = kani::any::<bool>();

    let decision = disposal_quiescence_decision(effect_fenced, has_writable_secrets, is_quiet);

    if is_quiet {
        assert_eq!(decision, DisposalQuiescenceDecision::Complete);
    } else if has_writable_secrets {
        // Rotated durable secrets must ALWAYS fail closed when unquiet.
        assert_eq!(
            decision,
            DisposalQuiescenceDecision::FailClosedWritableSecrets
        );
    } else if effect_fenced {
        // Fenced terminal disposal has no RunV1 in-container harvest and must
        // NEVER livelock on failed/deleting Pods.
        assert_eq!(decision, DisposalQuiescenceDecision::Complete);
    } else {
        // Effectless disposal still reports skipped in-container reads.
        assert_eq!(
            decision,
            DisposalQuiescenceDecision::ReportSkippedMemoryHarvest
        );
    }
}
