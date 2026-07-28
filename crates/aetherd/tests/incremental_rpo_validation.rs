//! Integration validation for EPIC-06.4 (async ZVOL replication).
//!
//! Drives [`ZfsReplicator`] through a simulated 5-minute cron cadence with a
//! recording transport and a hand-driven clock, asserting the RPO guarantees:
//! the replicated baseline forms an unbroken snapshot chain, advances only on
//! success, and bridges a failed interval on the next run.

use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use aetherd::storage::replication::{
    Clock, ReplicationReport, ReplicationTarget, SnapshotTransport, TransferKind, TransferRequest,
    ZfsReplicator,
};
use aetherd::storage::zfs::MockZvolManager;
use aetherd::storage::ZvolManager;

/// Clock advanced by the test to mimic the 5-minute replication interval.
struct StepClock(AtomicU64);
impl Clock for StepClock {
    fn now_unix(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}
impl StepClock {
    fn tick_forward(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }
}

/// Records requests; can be armed to fail exactly one transfer.
#[derive(Default)]
struct RecordingTransport {
    seen: Mutex<Vec<TransferRequest>>,
    fail_once: AtomicBool,
}
#[async_trait]
impl SnapshotTransport for RecordingTransport {
    async fn transfer(&self, req: &TransferRequest) -> io::Result<()> {
        if self.fail_once.swap(false, Ordering::SeqCst) {
            return Err(io::Error::other("simulated link flap"));
        }
        self.seen.lock().unwrap().push(req.clone());
        Ok(())
    }
}

const INTERVAL: u64 = 300; // 5 minutes, the RPO bound.

async fn make_replicator(
    transport: Arc<RecordingTransport>,
    clock: Arc<StepClock>,
) -> ZfsReplicator {
    let zvols = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
    zvols.create_zvol("vm-abc", 4096).await.unwrap();
    ZfsReplicator::new(
        "vm-abc",
        "tank/vm-abc",
        "repl",
        zvols,
        transport,
        ReplicationTarget::new("blade-10.storage", "aether", "tank/vm-abc"),
        clock,
    )
}

#[tokio::test]
async fn replication_chain_is_full_then_unbroken_increments() {
    let transport = Arc::new(RecordingTransport::default());
    let clock = Arc::new(StepClock(AtomicU64::new(1_000)));
    let repl = make_replicator(transport.clone(), clock.clone()).await;

    // Five ticks at the RPO interval.
    let mut reports = Vec::new();
    for _ in 0..5 {
        reports.push(repl.replicate_once().await.unwrap());
        clock.tick_forward(INTERVAL);
    }

    // First run seeds a full baseline; the rest are increments.
    assert_eq!(
        reports[0],
        ReplicationReport::Full {
            snapshot: "repl-1000".to_string()
        }
    );
    // Each increment's `from` must equal the previous run's `to`: an unbroken chain.
    let mut prev_to = "repl-1000".to_string();
    for (i, report) in reports.iter().enumerate().skip(1) {
        let expected_to = format!("repl-{}", 1_000 + (i as u64) * INTERVAL);
        assert_eq!(
            *report,
            ReplicationReport::Incremental {
                from: prev_to.clone(),
                to: expected_to.clone(),
            },
            "run {i} must chain from the prior baseline"
        );
        prev_to = expected_to;
    }

    assert_eq!(transport.seen.lock().unwrap().len(), 5);
}

#[tokio::test]
async fn failed_interval_is_bridged_on_next_run_preserving_chain() {
    let transport = Arc::new(RecordingTransport::default());
    let clock = Arc::new(StepClock(AtomicU64::new(0)));
    let repl = make_replicator(transport.clone(), clock.clone()).await;

    // t=0: full baseline.
    assert_eq!(
        repl.replicate_once().await.unwrap(),
        ReplicationReport::Full {
            snapshot: "repl-0".to_string()
        }
    );

    // t=300: transport flaps — the baseline must NOT advance.
    transport.fail_once.store(true, Ordering::SeqCst);
    clock.tick_forward(INTERVAL);
    assert!(repl.replicate_once().await.is_err());

    // t=600: next run bridges the gap incrementally from the last GOOD baseline
    // (repl-0), so the standby stays consistent — no lost link in the chain.
    clock.tick_forward(INTERVAL);
    assert_eq!(
        repl.replicate_once().await.unwrap(),
        ReplicationReport::Incremental {
            from: "repl-0".to_string(),
            to: "repl-600".to_string()
        }
    );

    // Only the two successful transfers were shipped; the failed one was not recorded.
    let seen = transport.seen.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(matches!(seen[0].kind, TransferKind::Full { .. }));
    assert!(matches!(seen[1].kind, TransferKind::Incremental { .. }));
}
