//! Deterministic multi-host TCP network simulations powered by `turmoil`.
//!
//! Validates Coordinator <-> Worker protocol invariants under deterministic
//! network partitions, link repair, lost ACKs after commit, and bidirectional
//! packet loss / latency jitter using virtual time (completes in milliseconds).

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const COORD_ADDR: &str = "coordinator:9000";

async fn run_idempotent_coordinator(applied_ops: Arc<Mutex<HashSet<String>>>) -> turmoil::Result {
    let listener = turmoil::net::TcpListener::bind("0.0.0.0:9000").await?;
    loop {
        let (stream, _) = listener.accept().await?;
        let ops = applied_ops.clone();
        tokio::spawn(async move {
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let op_id = line.trim().to_owned();
                if op_id.is_empty() {
                    continue;
                }
                let reply = if op_id == "PING" {
                    "PONG\n"
                } else {
                    let is_new = ops.lock().expect("lock").insert(op_id);
                    if is_new { "APPLIED\n" } else { "REPLAYED\n" }
                };
                if writer.write_all(reply.as_bytes()).await.is_err() {
                    break;
                }
            }
        });
    }
}

async fn send_rpc_once(payload: &str, timeout: Duration) -> Result<String, String> {
    tokio::time::timeout(timeout, async {
        let mut stream = turmoil::net::TcpStream::connect(COORD_ADDR)
            .await
            .map_err(|e| format!("connect: {e}"))?;
        stream
            .write_all(format!("{payload}\n").as_bytes())
            .await
            .map_err(|e| format!("write: {e}"))?;
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        let n = reader
            .read_line(&mut line)
            .await
            .map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            return Err("eof before ack".into());
        }
        Ok(line.trim().to_owned())
    })
    .await
    .map_err(|_| "timeout".to_owned())?
}

#[test]
fn turmoil_partition_and_heal_preserves_idempotent_claim_commit() {
    // Cause/effect table:
    // C1 healthy link -> op-1 commits once (APPLIED).
    // C2 partition("worker", "coordinator") -> op-2 times out (outcome unknown),
    //    worker preserves exact op_id without fabricating a new identity.
    // C3 repair("worker", "coordinator") -> retry of op-2 applies once (APPLIED).
    // C4 post-commit lost-ACK replay of op-2 -> REPLAYED, applied set size stays 2.
    let applied = Arc::new(Mutex::new(HashSet::<String>::new()));
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(30))
        .build();

    let server_ops = applied.clone();
    sim.host("coordinator", move || {
        let ops = server_ops.clone();
        async move { run_idempotent_coordinator(ops).await }
    });

    let client_ops = applied.clone();
    sim.client("worker", async move {
        // C1: baseline commit
        let r1 = send_rpc_once("op-1", Duration::from_secs(2))
            .await
            .expect("C1 baseline op-1 must apply");
        assert_eq!(r1, "APPLIED");

        // C2: deterministic network partition
        turmoil::partition("worker", "coordinator");
        let r2_partitioned = send_rpc_once("op-2", Duration::from_millis(500)).await;
        assert!(
            r2_partitioned.is_err(),
            "C2 partitioned op-2 must fail closed as unknown: {r2_partitioned:?}"
        );
        assert_eq!(
            client_ops.lock().unwrap().len(),
            1,
            "C2 partitioned request never mutated coordinator"
        );

        // C3: heal partition and retry exact same op_id
        turmoil::repair("worker", "coordinator");
        let r2_healed = send_rpc_once("op-2", Duration::from_secs(2))
            .await
            .expect("C3 healed op-2 retry must apply");
        assert_eq!(r2_healed, "APPLIED");

        // C4: lost-ACK replay of op-2 must absorb idempotently
        let r2_replay = send_rpc_once("op-2", Duration::from_secs(2))
            .await
            .expect("C4 exact op-2 replay must succeed");
        assert_eq!(r2_replay, "REPLAYED");
        assert_eq!(
            client_ops.lock().unwrap().len(),
            2,
            "C4 replay never double-applies"
        );
        Ok(())
    });

    sim.run().expect("turmoil partition/heal simulation passes");
}

async fn send_heartbeat_with_virtual_backoff() -> bool {
    // awaken-allow(wait): bounded exponential backoff under turmoil deterministic virtual clock.
    for attempt in 0..8usize {
        if let Ok(reply) = send_rpc_once("PING", Duration::from_millis(600)).await
            && reply == "PONG"
        {
            return true;
        }
        // awaken-allow(wait): virtual turmoil clock advances deterministically without wall time.
        tokio::time::sleep(Duration::from_millis(50 << attempt.min(3))).await;
    }
    false
}

#[test]
fn turmoil_packet_loss_and_jitter_recovers_bounded_heartbeat() {
    // Deterministic lossy/jittery link: bounded heartbeat retries converge cleanly.
    let applied = Arc::new(Mutex::new(HashSet::<String>::new()));
    let mut sim = turmoil::Builder::new()
        .simulation_duration(Duration::from_secs(60))
        .min_message_latency(Duration::from_millis(20))
        .max_message_latency(Duration::from_millis(80))
        .fail_rate(0.15)
        .build();

    let server_ops = applied.clone();
    sim.host("coordinator", move || {
        let ops = server_ops.clone();
        async move { run_idempotent_coordinator(ops).await }
    });

    sim.client("worker", async move {
        let mut succeeded = 0usize;
        for beat in 1..=5usize {
            assert!(
                send_heartbeat_with_virtual_backoff().await,
                "heartbeat {beat} must converge under 15% packet loss"
            );
            succeeded += 1;
        }
        assert_eq!(succeeded, 5);
        Ok(())
    });

    sim.run()
        .expect("turmoil lossy heartbeat simulation passes");
}
