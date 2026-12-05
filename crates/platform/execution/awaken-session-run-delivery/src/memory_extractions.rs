// @formal surface obligation=memory_extraction.unknown_execution_never_reenters_retry
// @formal reason: The original process-owned extraction repository, claim owner and background
// @formal reason: registration move without the model/Sandbox executor. The existing Memory controller
// @formal reason: still owns every durable claim, lease, retry, mutation and receipt transition.
//! Recover Memory intents through their existing controller and process task registry.

use std::sync::Arc;

use awaken_ext_memory::{
    MemoryExtractionController, MemoryExtractionDriver, MemoryExtractionError,
    MemoryExtractionRepository,
};

use crate::{BackgroundRuns, BackgroundWorkClass};

/// Process-owned collaborators for Memory recovery, shared by the embedded
/// extractor and the Coordinator's Worker-dispatched extractor. This is not an
/// additional outbox or scheduler; the controller drives the injected repository.
pub struct MemoryExtractions {
    repository: Arc<dyn MemoryExtractionRepository>,
    background: Arc<BackgroundRuns>,
    clock: Arc<dyn awaken_time::WallClock>,
    owner: String,
}

impl MemoryExtractions {
    pub fn new(
        repository: Arc<dyn MemoryExtractionRepository>,
        background: Arc<BackgroundRuns>,
        clock: Arc<dyn awaken_time::WallClock>,
    ) -> Self {
        Self {
            repository,
            background,
            clock,
            owner: format!("memory-extractor:{}", uuid::Uuid::now_v7()),
        }
    }

    /// The originally selected durable authority, never a fallback store.
    #[must_use]
    pub fn repository(&self) -> Arc<dyn MemoryExtractionRepository> {
        self.repository.clone()
    }

    #[must_use]
    pub fn background(&self) -> Arc<BackgroundRuns> {
        self.background.clone()
    }

    /// Commands and recovery use the same controller identity and clock.
    #[must_use]
    pub fn controller(&self) -> MemoryExtractionController {
        MemoryExtractionController::new(
            self.repository.clone(),
            self.owner.clone(),
            self.clock.clone(),
        )
    }

    /// Recover one already-ready binding. The binding's driver is the sole
    /// selector; a failed preflight remains visible and an empty scan spawns nothing.
    pub async fn recover(
        &self,
        session: &str,
        driver: Arc<dyn MemoryExtractionDriver>,
    ) -> Result<bool, MemoryExtractionError> {
        let controller = self.controller();
        if !controller.has_recoverable(driver.as_ref()).await? {
            return Ok(false);
        }
        let controller_owner = self.owner.clone();
        self.background
            .spawn(
                BackgroundWorkClass::ExternalDurable {
                    durable_intent_id: format!("memory-extraction:{session}"),
                },
                async move {
                    tracing::debug!(
                        controller_owner = %controller_owner,
                        "Memory extraction background drive began"
                    );
                    controller.drive_recoverable(driver.as_ref()).await;
                    tracing::debug!(
                        controller_owner = %controller_owner,
                        "Memory extraction background drive returned"
                    );
                },
            )
            .await;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use awaken_ext_memory::{MemoryExtractionIntent, PutMemoryExtractionOutcome};

    struct NoopExtractionRepo;

    #[async_trait::async_trait]
    impl MemoryExtractionRepository for NoopExtractionRepo {
        async fn put_extraction_if_absent(
            &self,
            _intent: MemoryExtractionIntent,
        ) -> Result<PutMemoryExtractionOutcome, MemoryExtractionError> {
            Ok(PutMemoryExtractionOutcome::Inserted)
        }
        async fn get_extraction(
            &self,
            _intent_id: &str,
        ) -> Result<Option<MemoryExtractionIntent>, MemoryExtractionError> {
            Ok(None)
        }
        async fn extraction_cursor(
            &self,
            _thread_id: &str,
        ) -> Result<usize, MemoryExtractionError> {
            Ok(0)
        }
        async fn recoverable_extractions(
            &self,
            _limit: usize,
        ) -> Result<Vec<MemoryExtractionIntent>, MemoryExtractionError> {
            Ok(Vec::new())
        }
        async fn compare_and_swap_extraction(
            &self,
            _expected_revision: u64,
            _next: MemoryExtractionIntent,
        ) -> Result<(), MemoryExtractionError> {
            Ok(())
        }
    }

    #[test]
    fn memory_extractions_mint_distinct_uuid_owners() {
        let repo: Arc<dyn MemoryExtractionRepository> = Arc::new(NoopExtractionRepo);
        let bg = Arc::new(BackgroundRuns::new());
        let clock = awaken_time::system_clock();
        let first = MemoryExtractions::new(repo.clone(), bg.clone(), clock.clone());
        let second = MemoryExtractions::new(repo, bg, clock);
        assert_ne!(first.owner, second.owner);
        let raw = first
            .owner
            .strip_prefix("memory-extractor:")
            .expect("expected prefix");
        assert!(uuid::Uuid::parse_str(raw).is_ok(), "owner must carry UUID");
    }
}
