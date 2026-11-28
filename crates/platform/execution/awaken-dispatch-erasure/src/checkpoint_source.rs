// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Immutable source preparation preserves the original checkpoint allocation before
// @formal reason: erasure. It performs no SDK operation and grants no claim/Run authority.
//! Claim-fenced checkpoint source roles, selected before erasure or reached over transport.
use awaken_agent_contract::stream::checkpoint::{StreamCheckpointError, StreamCheckpointStore};
use awaken_dispatch_contract::CommitEpochGuard;
use std::sync::Arc;

/// Implemented by the original concrete source before SDK erasure.
pub trait CheckpointSourcePreparation: Send + Sync {
    fn prepare_checkpoint(
        self: Arc<Self>,
        guard: &CommitEpochGuard,
    ) -> Result<Arc<dyn StreamCheckpointStore>, StreamCheckpointError>;
}

#[derive(Clone)]
enum Preparation {
    Unshared,
    Retained(Arc<dyn CheckpointSourcePreparation>),
}

/// One original store and its source capability, never another SDK adapter.
/// A typed constructor supplies both roles from the same actual allocation.
#[derive(Clone)]
pub struct CheckpointSource {
    store: Arc<dyn StreamCheckpointStore>,
    preparation: Preparation,
}

impl CheckpointSource {
    /// An explicit unsupported-retained choice, not a fallback/default SPI.
    #[must_use]
    pub fn unshared(store: Arc<dyn StreamCheckpointStore>) -> Self {
        Self {
            store,
            preparation: Preparation::Unshared,
        }
    }

    #[must_use]
    pub fn with_preparation<S>(store: Arc<S>) -> Self
    where
        S: StreamCheckpointStore + CheckpointSourcePreparation + 'static,
    {
        let sdk = store.clone();
        Self {
            store: sdk,
            preparation: Preparation::Retained(store),
        }
    }

    /// Ordinary consumers receive the same selected SDK Arc.
    #[must_use]
    pub fn store(&self) -> Arc<dyn StreamCheckpointStore> {
        self.store.clone()
    }

    #[must_use]
    pub fn matches(&self, store: &Arc<dyn StreamCheckpointStore>) -> bool {
        Arc::ptr_eq(&self.store, store)
    }

    /// Borrow the non-Sync guard only synchronously; selected views own their
    /// resource and no future can retain this borrow.
    pub fn prepare(
        &self,
        guard: &CommitEpochGuard,
    ) -> Result<Arc<dyn StreamCheckpointStore>, StreamCheckpointError> {
        match &self.preparation {
            Preparation::Unshared if guard.has_resource() => Err(StreamCheckpointError::Storage(
                "checkpoint source does not support the retained transaction resource".into(),
            )),
            Preparation::Unshared => Ok(self.store.clone()),
            Preparation::Retained(prepare) => prepare.clone().prepare_checkpoint(guard),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_agent_contract::agent::message::{Id as MessageId, Message, Role};
    use awaken_agent_contract::observation::Observed;
    use awaken_agent_contract::stream::checkpoint::StreamCheckpoint;
    use awaken_agent_contract::{RunId, ThreadId};
    use awaken_dispatch_contract::RunDispatch;
    use awaken_runtime_contract::resolved::ModelBinding;
    use awaken_runtime_contract::{ExecutableAgentSnapshot, RunActivation};
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Default)]
    struct NeverIo(AtomicUsize);

    #[async_trait::async_trait]
    impl StreamCheckpointStore for NeverIo {
        async fn get(&self, _: &str) -> Observed<StreamCheckpoint> {
            panic!("selection performed I/O")
        }
        async fn put(&self, _: StreamCheckpoint) -> Result<(), StreamCheckpointError> {
            panic!("selection performed I/O")
        }
        async fn delete(&self, _: &str) -> Result<(), StreamCheckpointError> {
            panic!("selection performed I/O")
        }
    }
    impl CheckpointSourcePreparation for NeverIo {
        fn prepare_checkpoint(
            self: Arc<Self>,
            guard: &CommitEpochGuard,
        ) -> Result<Arc<dyn StreamCheckpointStore>, StreamCheckpointError> {
            assert!(
                !guard.has_resource(),
                "this fixture supplies no PG qualification"
            );
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(self)
        }
    }

    #[test]
    fn source_selection_retains_identity_and_never_invents_retained_support() {
        // C1 ordinary guard / retained resource; C2 explicit unshared / typed
        // preparer. S1 unshared+ordinary -> exact original SDK Arc; S2 unshared
        // +retained -> error before any SDK call; S3 typed+ordinary -> same
        // allocation's preparer exactly once, still zero SDK operations.
        // The actual PG source/closed/foreign laws belong to live PG cases.
        // The retained preparation role is the original allocation directly,
        // with no second forwarding closure. S3 still calls its preparer once
        // and returns the same SDK Arc; Clone reference counts are not an
        // authorization or lifecycle receipt.
        // The original case now lives with the execution binding owner. Build
        // the same legal ordinary Run shape through public value constructors;
        // no backend, executable projection or alternative fixture is opened.
        let request = RunDispatch::new(RunActivation::new(
            RunId("run-1".into()),
            ThreadId("thrd-1".into()),
            ExecutableAgentSnapshot::builder("snap")
                .model(
                    ModelBinding::parse("prov", "model", "acp:test")
                        .expect("complete source-selection fixture model binding"),
                )
                .build(),
            vec![Message::text(MessageId("u1".into()), Role::User, "go")],
        ));
        let store = Arc::new(NeverIo::default());
        let sdk: Arc<dyn StreamCheckpointStore> = store.clone();
        let ordinary = CommitEpochGuard::new(
            (),
            awaken_dispatch_contract::CommitEpochObservation {
                request: request.clone(),
                expires_ms: 10,
                cancellation_requested: false,
                physical_slot: awaken_dispatch_contract::PhysicalAttemptSlot::Empty,
                // S1 has no backend or physical record; this is no parking evidence.
                physical_attempt: None,
            },
        );
        let source = CheckpointSource::unshared(sdk.clone());
        assert!(source.matches(&sdk), "S1");
        assert!(
            Arc::ptr_eq(&source.store(), &sdk),
            "S1 getter is a projection"
        );
        assert!(Arc::ptr_eq(&source.prepare(&ordinary).unwrap(), &sdk), "S1");
        let retained = CommitEpochGuard::new_releasing_with_resource(
            Arc::new(()),
            async { Ok(()) },
            awaken_dispatch_contract::CommitEpochObservation {
                request: request.clone(),
                expires_ms: 10,
                cancellation_requested: false,
                physical_slot: awaken_dispatch_contract::PhysicalAttemptSlot::Empty,
                // S2 only supplies an opaque resource, never an actual attempt.
                physical_attempt: None,
            },
        );
        assert!(source.prepare(&retained).is_err(), "S2");
        assert_eq!(
            store.0.load(Ordering::SeqCst),
            0,
            "S1/S2 no inferred preparer"
        );
        let prepared = CheckpointSource::with_preparation(store.clone());
        assert!(prepared.matches(&sdk), "S3");
        assert!(
            Arc::ptr_eq(&prepared.prepare(&ordinary).unwrap(), &sdk),
            "S3"
        );
        assert_eq!(store.0.load(Ordering::SeqCst), 1, "S3 exact source prep");
    }
}
