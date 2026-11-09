//! Count calls at the existing HTTP fixture's checkpoint boundary.
use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Default)]
pub(super) struct CheckpointCalls {
    inner: MemoryStreamCheckpointStore,
    calls: AtomicUsize,
}
impl CheckpointCalls {
    pub(super) fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}
#[async_trait::async_trait]
impl StreamCheckpointStore for CheckpointCalls {
    async fn get(&self, run: &str) -> Observed<StreamCheckpoint> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.get(run).await
    }
    async fn put(
        &self,
        value: StreamCheckpoint,
    ) -> Result<(), awaken_agent_contract::stream::checkpoint::StreamCheckpointError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.put(value).await
    }
    async fn delete(
        &self,
        run: &str,
    ) -> Result<(), awaken_agent_contract::stream::checkpoint::StreamCheckpointError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.inner.delete(run).await
    }
}
