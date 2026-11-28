// @formal entrypoint session_run.reservation_ttl_uses_store_clock
//! Construction and clock ownership for the in-memory dispatch adapter.

use std::sync::Arc;

use awaken_sync::InvariantLock;

use super::State;

/// In-memory durable-ingress store. Cloneable handles share one state.
#[cfg_attr(
    not(any(test, feature = "test-support")),
    expect(
        unreachable_pub,
        reason = "the public reference adapter is exported only with test-support; production reuses its private transition kernel"
    )
)]
pub struct MemoryDispatchStore {
    pub(super) state: Arc<InvariantLock<State>>,
    pub(super) authority: Arc<tokio::sync::Mutex<()>>,
    pub(super) clock: Arc<dyn awaken_time::WallClock>,
}

impl std::fmt::Debug for MemoryDispatchStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("MemoryDispatchStore")
            .finish_non_exhaustive()
    }
}

impl MemoryDispatchStore {
    /// The clock is required, and there is deliberately no default.
    ///
    /// This store judges its own rows: whether a lease has expired, whether a
    /// retry is due, when a reservation lapses. A hidden `SystemClock` default
    /// made it possible to hand a test a `ManualClock`, move it, and watch the
    /// assertions pass while the store answered from wall time -- the test had
    /// stopped exercising the boundary it was named for, and said nothing.
    /// Naming the clock at construction cannot make that mistake impossible,
    /// but it does make it impossible to make *silently*: a caller that wants
    /// wall time now says so.
    #[must_use]
    #[cfg_attr(
        not(any(test, feature = "test-support")),
        expect(
            unreachable_pub,
            reason = "the public reference adapter is exported only with test-support; production reuses its private transition kernel"
        )
    )]
    pub fn new(clock: Arc<dyn awaken_time::WallClock>) -> Self {
        Self {
            state: Arc::new(InvariantLock::new(State::new(clock.clone()))),
            authority: Arc::new(tokio::sync::Mutex::new(())),
            clock,
        }
    }
}
