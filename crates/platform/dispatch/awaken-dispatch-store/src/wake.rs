// @formal surface requirement=dispatch.durable_ingress.claim_and_delivery
// @formal reason: Coordinator-owned PostgreSQL and NATS hints use the one shared WakeSignal port.
// @formal reason: Lost or duplicate hints only affect latency; durable claim and polling retain authority.
//! Coordinator-owned PostgreSQL and NATS wake transports over the shared hint port.

use async_trait::async_trait;
use awaken_dispatch_contract::DispatchError;
use awaken_dispatch_contract::WakeSignal;
use std::sync::Arc;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Bounded deadline for best-effort NATS wake hint publication so a stalled
/// or half-open broker never blocks durable dispatch commit/enqueue hot-paths.
#[cfg(feature = "nats")]
const NATS_WAKE_PUBLISH_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

#[cfg(feature = "nats")]
const NATS_WAKE_RETRY_BASE_MS: u64 = 100;

#[cfg(feature = "nats")]
const NATS_WAKE_RETRY_CAP_MS: u64 = 2_000;

#[cfg(feature = "nats")]
const fn nats_wake_retry_delay_ms(consecutive_failures: u32) -> u64 {
    let shift = if consecutive_failures > 6 {
        6
    } else {
        consecutive_failures
    };
    let delay = NATS_WAKE_RETRY_BASE_MS.saturating_mul(1_u64 << shift);
    if delay > NATS_WAKE_RETRY_CAP_MS {
        NATS_WAKE_RETRY_CAP_MS
    } else {
        delay
    }
}

/// Maximum buffered NATS shard hints per Coordinator instance before oldest hints
/// are dropped (hints are best-effort; durable polling retains authority).
#[cfg(feature = "nats")]
const NATS_WAKE_QUEUE_CAPACITY: usize = 256;

/// Shared bounded shard-hint queue fed by one background NATS queue-group
/// subscriber task so concurrent `wait_shard()` callers never hold an async
/// mutex across network `.await` calls.
#[cfg(feature = "nats")]
struct NatsShardMailbox {
    pending: awaken_sync::LeafLock<std::collections::VecDeque<Option<u8>>>,
    notify: Notify,
}

#[cfg(feature = "nats")]
impl NatsShardMailbox {
    fn new() -> Self {
        Self {
            pending: awaken_sync::LeafLock::new(std::collections::VecDeque::new()),
            notify: Notify::new(),
        }
    }

    fn push(&self, shard: Option<u8>) {
        let mut queue = self.pending.lock();
        if queue.len() >= NATS_WAKE_QUEUE_CAPACITY {
            let _ = queue.pop_front();
        }
        queue.push_back(shard);
        drop(queue);
        self.notify.notify_one();
    }

    fn try_pop(&self) -> Option<Option<u8>> {
        self.pending.lock().pop_front()
    }
}

/// NATS-backed wake signal: publishes and awaits an empty message on a subject,
/// fanning the hint across a node fleet. Core NATS (not JetStream) — these are
/// fire-and-forget hints, exactly the at-most-once semantics a hint allows.
#[cfg(feature = "nats")]
pub struct NatsWakeSignal {
    client: async_nats::Client,
    subject: String,
    consecutive_wait_failures: std::sync::atomic::AtomicU32,
    mailbox: Arc<NatsShardMailbox>,
    reader_started: tokio::sync::OnceCell<()>,
    shutdown: CancellationToken,
}

#[cfg(feature = "nats")]
impl NatsWakeSignal {
    /// Connect to a NATS server and publish/await hints on `subject`.
    pub async fn connect(url: &str, subject: impl Into<String>) -> Result<Self, DispatchError> {
        let client = async_nats::connect(url)
            .await
            .map_err(|err| DispatchError::Rejected(err.to_string()))?;
        Ok(Self {
            client,
            subject: subject.into(),
            consecutive_wait_failures: std::sync::atomic::AtomicU32::new(0),
            mailbox: Arc::new(NatsShardMailbox::new()),
            reader_started: tokio::sync::OnceCell::new(),
            shutdown: CancellationToken::new(),
        })
    }

    async fn backoff_after_wait_failure(&self) {
        let attempt = self
            .consecutive_wait_failures
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let delay = std::time::Duration::from_millis(nats_wake_retry_delay_ms(attempt));
        tokio::time::sleep(delay).await;
    }

    fn reset_wait_failures(&self) {
        self.consecutive_wait_failures
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    async fn ensure_shard_reader(&self) {
        let _ = self
            .reader_started
            .get_or_init(|| async {
                let client = self.client.clone();
                let subject = self.subject.clone();
                let queue_group = format!("{subject}.claimers");
                let initial_sub = client
                    .queue_subscribe(subject.clone(), queue_group.clone())
                    .await
                    .ok();
                let mailbox = Arc::clone(&self.mailbox);
                let cancelled = self.shutdown.clone();
                tokio::spawn(async move {
                    use futures_lite::StreamExt;
                    let mut subscriber = initial_sub;
                    let mut backoff_ms: u64 = 250;
                    loop {
                        if subscriber.is_none() {
                            match client
                                .queue_subscribe(subject.clone(), queue_group.clone())
                                .await
                            {
                                Ok(sub) => {
                                    subscriber = Some(sub);
                                    backoff_ms = 250;
                                }
                                Err(error) => {
                                    tracing::warn!(
                                        subject = %subject,
                                        backoff_ms,
                                        error = %error,
                                        "NATS wake queue_subscribe failed; backing off"
                                    );
                                    tokio::select! {
                                        biased;
                                        _ = cancelled.cancelled() => break,
                                        _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                                    }
                                    backoff_ms = (backoff_ms.saturating_mul(2)).min(5_000);
                                    continue;
                                }
                            }
                        }
                        let Some(sub) = subscriber.as_mut() else {
                            continue;
                        };
                        tokio::select! {
                            biased;
                            _ = cancelled.cancelled() => break,
                            next_msg = sub.next() => {
                                match next_msg {
                                    Some(message) => {
                                        backoff_ms = 250;
                                        mailbox.push(message.payload.first().copied());
                                    }
                                    None => {
                                        tracing::warn!(
                                            subject = %subject,
                                            backoff_ms,
                                            "NATS wake queue subscription ended; reconnecting"
                                        );
                                        subscriber = None;
                                        mailbox.push(None);
                                        tokio::select! {
                                            biased;
                                            _ = cancelled.cancelled() => break,
                                            _ = tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)) => {}
                                        }
                                        backoff_ms = (backoff_ms.saturating_mul(2)).min(5_000);
                                    }
                                }
                            }
                        }
                    }
                });
            })
            .await;
    }
}

#[cfg(feature = "nats")]
impl Drop for NatsWakeSignal {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[cfg(feature = "nats")]
#[async_trait]
impl WakeSignal for NatsWakeSignal {
    async fn publish(&self) -> Result<(), DispatchError> {
        tokio::time::timeout(
            NATS_WAKE_PUBLISH_TIMEOUT,
            self.client.publish(self.subject.clone(), Vec::new().into()),
        )
        .await
        .map_err(|_| DispatchError::unavailable("NATS wake publish timed out"))?
        .map_err(|err| DispatchError::unavailable(err.to_string()))
    }

    async fn publish_shard(&self, shard: u8) -> Result<(), DispatchError> {
        tokio::time::timeout(
            NATS_WAKE_PUBLISH_TIMEOUT,
            self.client
                .publish(self.subject.clone(), vec![shard].into()),
        )
        .await
        .map_err(|_| DispatchError::unavailable("NATS wake shard publish timed out"))?
        .map_err(|error| DispatchError::unavailable(error.to_string()))
    }

    async fn wait_shard(&self) -> Option<u8> {
        self.ensure_shard_reader().await;
        loop {
            // Register interest BEFORE checking the queue so no hint pushed
            // between `try_pop` and `.await` can be missed.
            let notified = self.mailbox.notify.notified();
            if let Some(shard) = self.mailbox.try_pop() {
                return shard;
            }
            notified.await;
        }
    }

    async fn wait(&self) {
        use futures_lite::StreamExt;
        // A lost subscription is tolerable (the poll fallback still drains),
        // and bounded exponential backoff prevents tight-spinning while NATS
        // is unreachable.
        match self.client.subscribe(self.subject.clone()).await {
            Ok(mut sub) => {
                if sub.next().await.is_some() {
                    self.reset_wait_failures();
                } else {
                    self.backoff_after_wait_failure().await;
                }
            }
            Err(error) => {
                tracing::warn!(
                    subject = %self.subject,
                    error = %error,
                    "NATS wake subscribe failed; backing off"
                );
                self.backoff_after_wait_failure().await;
            }
        }
    }
}

/// Postgres `LISTEN`/`NOTIFY` wake signal (B-P2, ADR-0021 §9). When the dispatch
/// store *is* Postgres, this fans the hint across every node connected to the same
/// database with **no extra infrastructure** — `publish` fires `pg_notify` (emit it
/// inside the enqueue transaction for same-commit delivery) and `wait` blocks on a
/// `PgListener`. Like every [`WakeSignal`] it is a hint; the poll fallback stays
/// authoritative, so a dropped notification only defers a drain.
pub struct PgNotifyWake {
    pool: sqlx::postgres::PgPool,
    channel: String,
    /// In-process fan-out: the single background listener nudges this, every drain
    /// task waits on it. Keeps `wait` off the connection pool.
    local: Arc<Notify>,
    shard: Arc<std::sync::atomic::AtomicU16>,
    shutdown: CancellationToken,
    listener: Option<tokio::task::JoinHandle<()>>,
}

impl PgNotifyWake {
    /// Wake over `channel` on the same database as the dispatch store `pool`.
    ///
    /// Each instance reserves one extra database connection for LISTEN, using
    /// the dispatch pool's connection options. It never takes an authority
    /// checkout while listening or reconnecting. NOTIFY uses the dispatch pool.
    pub fn new(pool: sqlx::postgres::PgPool, channel: impl Into<String>) -> Self {
        let channel = channel.into();
        let local = Arc::new(Notify::new());
        let listen_pool = awaken_sql_storage::postgres_pool_options()
            .max_connections(1)
            .connect_lazy_with((*pool.connect_options()).clone());
        let listen_channel = channel.clone();
        let waiters = local.clone();
        let shard = Arc::new(std::sync::atomic::AtomicU16::new(0));
        let latest = shard.clone();
        let shutdown = CancellationToken::new();
        let cancelled = shutdown.clone();
        let listener = tokio::spawn(async move {
            let listen = async {
                let mut backoff_ms: u64 = 500;
                loop {
                    match sqlx::postgres::PgListener::connect_with(&listen_pool).await {
                        Ok(mut listener) => match listener.listen(&listen_channel).await {
                            Ok(()) => {
                                // Keep reconnects under this task's backoff and cancellation.
                                listener.eager_reconnect(false);
                                backoff_ms = 500;
                                while let Ok(Some(message)) = listener.try_recv().await {
                                    let payload = message
                                        .payload()
                                        .parse::<u8>()
                                        .ok()
                                        .map_or(0, |v| u16::from(v) + 1);
                                    latest.store(payload, std::sync::atomic::Ordering::Relaxed);
                                    waiters.notify_waiters();
                                }
                                tracing::warn!(
                                    channel = %listen_channel,
                                    backoff_ms,
                                    "PgNotifyWake listener disconnected; reconnecting with backoff"
                                );
                            }
                            Err(error) => {
                                tracing::warn!(
                                    channel = %listen_channel,
                                    backoff_ms,
                                    error = %error,
                                    "PgNotifyWake LISTEN failed; backing off"
                                );
                            }
                        },
                        Err(error) => {
                            tracing::warn!(
                                channel = %listen_channel,
                                backoff_ms,
                                error = %error,
                                "PgNotifyWake connect failed; backing off"
                            );
                        }
                    }
                    // Reconnect after a failed connection or LISTEN with bounded exponential
                    // backoff (500ms -> 30s). The durable polling path covers missed hints.
                    tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms.saturating_mul(2)).min(30_000);
                }
            };
            tokio::select! {
                biased;
                _ = cancelled.cancelled() => {}
                _ = listen => {}
            }
            // SQLx unregisters LISTEN while returning the connection. Bound
            // shutdown even when the database has stopped answering.
            let _ =
                tokio::time::timeout(std::time::Duration::from_secs(5), listen_pool.close()).await;
        });
        Self {
            pool,
            channel,
            local,
            shard,
            shutdown,
            listener: Some(listener),
        }
    }

    async fn notify(&self, payload: &str) -> Result<(), DispatchError> {
        sqlx::query("SELECT pg_notify($1, $2)")
            .bind(&self.channel)
            .bind(payload)
            .execute(&self.pool)
            .await
            .map(|_| ())
            .map_err(|error| DispatchError::unavailable(error.to_string()))
    }

    /// Stop and join this signal's sole listener. Consuming ownership prevents
    /// one shared `Arc` reference from shutting down another live owner.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(listener) = self.listener.take() {
            let _ = listener.await;
        }
    }
}

impl Drop for PgNotifyWake {
    fn drop(&mut self) {
        // Dropping the last owner cancels acquisition, LISTEN, recv, or backoff.
        // These are only notification work; no durable operation is discarded.
        self.shutdown.cancel();
    }
}

#[async_trait]
impl WakeSignal for PgNotifyWake {
    async fn publish(&self) -> Result<(), DispatchError> {
        self.notify("").await
    }

    async fn publish_shard(&self, shard: u8) -> Result<(), DispatchError> {
        self.notify(&shard.to_string()).await
    }

    async fn wait_shard(&self) -> Option<u8> {
        self.wait().await;
        self.shard
            .swap(0, std::sync::atomic::Ordering::Relaxed)
            .checked_sub(1)
            .and_then(|shard| u8::try_from(shard).ok())
    }

    async fn wait(&self) {
        self.local.notified().await;
    }
}

#[cfg(all(test, feature = "nats"))]
#[path = "../tests/support/nats.rs"]
mod nats_tests;

#[cfg(all(test, feature = "nats"))]
mod nats_backoff_tests {
    use super::*;

    #[test]
    fn nats_wake_retry_backoff_is_monotone_and_capped() {
        let mut prev = 0;
        for attempt in 0..16 {
            let delay = nats_wake_retry_delay_ms(attempt);
            assert!(delay >= prev, "delay must be monotone non-decreasing");
            assert!(
                delay <= NATS_WAKE_RETRY_CAP_MS,
                "delay must be capped at {NATS_WAKE_RETRY_CAP_MS}ms"
            );
            prev = delay;
        }
        assert_eq!(nats_wake_retry_delay_ms(0), NATS_WAKE_RETRY_BASE_MS);
        assert_eq!(nats_wake_retry_delay_ms(10), NATS_WAKE_RETRY_CAP_MS);
    }

    #[test]
    fn nats_shard_mailbox_bounds_capacity_and_preserves_newest_hints() {
        let mailbox = NatsShardMailbox::new();
        for i in 0..(NATS_WAKE_QUEUE_CAPACITY + 10) {
            mailbox.push(Some((i % 256) as u8));
        }
        let mut popped = Vec::new();
        while let Some(v) = mailbox.try_pop() {
            popped.push(v);
        }
        assert_eq!(popped.len(), NATS_WAKE_QUEUE_CAPACITY);
        assert_eq!(popped[0], Some(10));
        assert_eq!(
            popped.last().copied(),
            Some(Some(((NATS_WAKE_QUEUE_CAPACITY + 9) % 256) as u8))
        );
    }
}
