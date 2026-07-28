//! Asynchronous ZVOL replication (EPIC-06.4).
//!
//! HA recovery re-launches a fenced node's VMs elsewhere and preserves their
//! network identity (see `aether-aggregator`'s MAC/IP work), but a VM is only
//! truly recoverable if its **disk** already exists on a standby. This module
//! closes that gap: it periodically snapshots a ZVOL and ships the delta to a
//! standby host via `zfs send | ssh … zfs recv`, so a recovered VM resumes with
//! at most one replication interval of data loss.
//!
//! **Placement.** In Aether's disaggregated storage model, VM disks are ZVOLs
//! owned by dedicated storage nodes (the iSCSI heads serving the JBOD) and
//! exported to compute blades as iSCSI LUNs — compute blades never own the
//! data. Replication therefore belongs on the storage node and is keyed to the
//! **ZVOL provisioning lifecycle**, not to VM launch: see
//! [`ReplicatingZvolManager`], which wraps a storage node's [`ZvolManager`] and
//! starts/stops replication as ZVOLs are created and destroyed.
//!
//! The built-in [`ZfsReplicator`] engine is retained as the dev/fallback data
//! path; a production deployment would slot a purpose-built replication engine
//! (e.g. `zrepl`, or array/DRBD-native replication over a dedicated fabric)
//! behind the [`SnapshotTransport`] seam.
//!
//! Design targets (from STORY-06.4):
//! - **FR-6.4.1** — a fresh snapshot is taken every interval (default 5 min).
//! - **FR-6.4.2** — deltas move as incremental `zfs send`/`recv` (`-I`).
//! - **NFR-6.4.1** — runs never overlap: a run still in flight when the next
//!   tick fires is skipped rather than stacked ([`ReplicationReport::SkippedInProgress`]).
//! - **NFR-6.4.2** — RPO is bounded by the interval: the replicated baseline
//!   advances *only* after a transfer succeeds, so a failed run simply retries
//!   from the last good baseline on the next tick.
//!
//! Everything is abstracted behind [`SnapshotTransport`] and [`Clock`] so the
//! orchestration is fully unit-testable without ZFS or a network; the production
//! [`RealSnapshotTransport`] is the thin shell-out over `zfs`/`ssh`.

use crate::storage::ZvolManager;
use async_trait::async_trait;
use std::collections::HashMap;
use std::io;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;

/// Monotonic wall-clock source, injected so snapshot labels are deterministic
/// under test. Production uses [`SystemClock`].
pub trait Clock: Send + Sync {
    /// Seconds since the Unix epoch.
    fn now_unix(&self) -> u64;
}

/// Real wall clock.
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// The standby host (and receiving dataset) a ZVOL is replicated to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplicationTarget {
    /// Standby chassis host reachable on the storage control network
    /// (e.g. `blade-10.storage`).
    pub host: String,
    /// SSH user used for the `zfs recv` side.
    pub user: String,
    /// Receiving dataset on the standby (e.g. `tank/vm-abc`).
    pub dataset: String,
}

impl ReplicationTarget {
    /// Convenience constructor.
    pub fn new(
        host: impl Into<String>,
        user: impl Into<String>,
        dataset: impl Into<String>,
    ) -> Self {
        Self {
            host: host.into(),
            user: user.into(),
            dataset: dataset.into(),
        }
    }
}

/// Whether this transfer establishes a baseline or ships a delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransferKind {
    /// First replication: send the whole snapshot as the baseline.
    Full {
        /// Snapshot to seed the standby with.
        snapshot: String,
    },
    /// Send the delta between the last replicated snapshot and a new one.
    Incremental {
        /// Last snapshot already present on the standby.
        from: String,
        /// New snapshot to advance the standby to.
        to: String,
    },
}

impl TransferKind {
    /// Build the `zfs send` argument vector for `dataset`.
    ///
    /// Uses `-I` (capital) for increments so any intermediary snapshots in the
    /// chain are replayed on the receiver, keeping the two sides consistent even
    /// if a prior tick's snapshot was taken but not yet sent.
    fn send_args(&self, dataset: &str) -> Vec<String> {
        match self {
            TransferKind::Full { snapshot } => {
                vec!["send".to_string(), format!("{dataset}@{snapshot}")]
            }
            TransferKind::Incremental { from, to } => vec![
                "send".to_string(),
                "-I".to_string(),
                format!("{dataset}@{from}"),
                format!("{dataset}@{to}"),
            ],
        }
    }
}

/// A single replication request handed to a [`SnapshotTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferRequest {
    /// Source dataset (e.g. `tank/vm-abc`).
    pub dataset: String,
    /// Full baseline or incremental delta.
    pub kind: TransferKind,
    /// Where the stream is received.
    pub target: ReplicationTarget,
}

/// What a replication tick actually did — the return of [`ZfsReplicator::replicate_once`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReplicationReport {
    /// Baseline established at `snapshot`.
    Full {
        /// The snapshot that now seeds the standby.
        snapshot: String,
    },
    /// Delta `from` → `to` shipped.
    Incremental {
        /// Prior baseline on the standby.
        from: String,
        /// New baseline on the standby.
        to: String,
    },
    /// A previous run was still in flight, so this tick was skipped (NFR-6.4.1).
    SkippedInProgress,
}

/// Ships a ZVOL snapshot (baseline or delta) to a standby host.
///
/// Abstracted so the replicator can be exercised without ZFS or a network. The
/// production impl is [`RealSnapshotTransport`].
#[async_trait]
pub trait SnapshotTransport: Send + Sync {
    /// Transfer the snapshot/delta described by `req`.
    async fn transfer(&self, req: &TransferRequest) -> io::Result<()>;
}

/// Production transport: `zfs send … | ssh <user>@<host> zfs recv -F <dataset>`.
///
/// The send and receive run as a real OS pipe; `recv -F` rolls the standby
/// forward to the incoming stream. Runs on a blocking thread to match the rest
/// of the ZFS integration in this crate. Not exercised by unit tests (no ZFS).
pub struct RealSnapshotTransport;

#[async_trait]
impl SnapshotTransport for RealSnapshotTransport {
    async fn transfer(&self, req: &TransferRequest) -> io::Result<()> {
        let send_args = req.kind.send_args(&req.dataset);
        let target = req.target.clone();
        tokio::task::spawn_blocking(move || run_send_recv(&send_args, &target)).await?
    }
}

/// Wire `zfs send` into `ssh … zfs recv` via a real OS pipe and wait for both.
fn run_send_recv(send_args: &[String], target: &ReplicationTarget) -> io::Result<()> {
    use std::process::{Command, Stdio};

    let mut send = Command::new("zfs")
        .args(send_args)
        .stdout(Stdio::piped())
        .spawn()?;
    let send_stdout = send
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("zfs send produced no stdout pipe"))?;

    let recv_status = Command::new("ssh")
        .arg(format!("{}@{}", target.user, target.host))
        .arg("zfs")
        .arg("recv")
        .arg("-F")
        .arg(&target.dataset)
        .stdin(Stdio::from(send_stdout))
        .status()?;

    let send_status = send.wait()?;
    if !send_status.success() {
        return Err(io::Error::other("zfs send failed"));
    }
    if !recv_status.success() {
        return Err(io::Error::other("zfs recv failed on standby"));
    }
    Ok(())
}

/// Mutable state guarded across ticks: the last snapshot known to be on the standby.
#[derive(Default)]
struct ReplState {
    last_replicated: Option<String>,
}

/// Replicates one ZVOL to one standby target on a fixed interval.
///
/// One instance manages one VM's disk; the blade daemon spawns a replicator per
/// active ZVOL. See the module docs for the RPO/overlap guarantees.
pub struct ZfsReplicator {
    /// ZVOL name as [`ZvolManager`] expects it (pool is added by the manager).
    zvol_name: String,
    /// Fully-qualified dataset (`pool/zvol`) for `zfs send`.
    dataset: String,
    /// Snapshot label prefix (e.g. `repl`).
    snapshot_prefix: String,
    zvols: Arc<dyn ZvolManager>,
    transport: Arc<dyn SnapshotTransport>,
    target: ReplicationTarget,
    clock: Arc<dyn Clock>,
    state: Mutex<ReplState>,
    /// Held for the duration of a run; `try_lock` failure means "still running".
    in_flight: Mutex<()>,
}

impl ZfsReplicator {
    /// Default replication cadence: 5 minutes (RPO bound, NFR-6.4.2).
    pub const DEFAULT_INTERVAL: Duration = Duration::from_secs(300);

    /// Create a replicator. `dataset` is the full `pool/zvol` used for
    /// `zfs send`; `zvol_name` is what [`ZvolManager`] snapshot calls expect.
    pub fn new(
        zvol_name: impl Into<String>,
        dataset: impl Into<String>,
        snapshot_prefix: impl Into<String>,
        zvols: Arc<dyn ZvolManager>,
        transport: Arc<dyn SnapshotTransport>,
        target: ReplicationTarget,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            zvol_name: zvol_name.into(),
            dataset: dataset.into(),
            snapshot_prefix: snapshot_prefix.into(),
            zvols,
            transport,
            target,
            clock,
            state: Mutex::new(ReplState::default()),
            in_flight: Mutex::new(()),
        }
    }

    /// Take a snapshot and replicate it (full the first time, incremental after).
    ///
    /// Idempotent w.r.t. failures: the replicated baseline advances only after a
    /// successful transfer, so a transport error is retried from the same
    /// baseline on the next tick (bounding data loss to the interval). Concurrent
    /// entry is refused — a run in flight yields [`ReplicationReport::SkippedInProgress`].
    pub async fn replicate_once(&self) -> io::Result<ReplicationReport> {
        // NFR-6.4.1: never let a slow run overlap the next tick.
        let _guard = match self.in_flight.try_lock() {
            Ok(g) => g,
            Err(_) => {
                log::warn!(
                    "replication for {} still in progress; skipping this tick",
                    self.dataset
                );
                return Ok(ReplicationReport::SkippedInProgress);
            }
        };

        // FR-6.4.1: fresh, uniquely-labelled snapshot each run.
        let label = format!("{}-{}", self.snapshot_prefix, self.clock.now_unix());
        self.zvols.create_snapshot(&self.zvol_name, &label).await?;

        let prior = { self.state.lock().await.last_replicated.clone() };
        let kind = match &prior {
            None => TransferKind::Full {
                snapshot: label.clone(),
            },
            Some(from) => TransferKind::Incremental {
                from: from.clone(),
                to: label.clone(),
            },
        };

        let req = TransferRequest {
            dataset: self.dataset.clone(),
            kind,
            target: self.target.clone(),
        };
        // On failure we deliberately do NOT advance the baseline.
        self.transport.transfer(&req).await?;

        self.state.lock().await.last_replicated = Some(label.clone());

        let report = match prior {
            None => ReplicationReport::Full { snapshot: label },
            Some(from) => ReplicationReport::Incremental { from, to: label },
        };
        log::info!(
            "replicated {} -> {}: {:?}",
            self.dataset,
            self.target.host,
            report
        );
        Ok(report)
    }

    /// Spawn the periodic replication loop. Missed ticks (a run that overran the
    /// interval) are skipped rather than bursting, complementing the in-flight
    /// guard in [`Self::replicate_once`].
    pub fn spawn(self: Arc<Self>, interval: Duration) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                ticker.tick().await;
                if let Err(e) = self.replicate_once().await {
                    log::error!("replication failed for {}: {e}", self.dataset);
                }
            }
        })
    }
}

/// Node-level replication policy: where standbys live and how often to replicate.
#[derive(Debug, Clone)]
pub struct ReplicationConfig {
    /// Standby chassis host that receives the streams.
    pub standby_host: String,
    /// SSH user on the standby.
    pub standby_user: String,
    /// Replication cadence (RPO bound).
    pub interval: Duration,
    /// Snapshot label prefix.
    pub snapshot_prefix: String,
}

impl ReplicationConfig {
    /// Config with the default 5-minute interval and `repl` snapshot prefix.
    pub fn new(standby_host: impl Into<String>, standby_user: impl Into<String>) -> Self {
        Self {
            standby_host: standby_host.into(),
            standby_user: standby_user.into(),
            interval: ZfsReplicator::DEFAULT_INTERVAL,
            snapshot_prefix: "repl".to_string(),
        }
    }
}

/// Owns the shared replication dependencies and the set of per-ZVOL replication
/// loops a storage node has running. [`ReplicatingZvolManager`] drives it from
/// the ZVOL provisioning lifecycle: a loop is started when a ZVOL is created and
/// stopped when it is destroyed.
pub struct ReplicationManager {
    zvols: Arc<dyn ZvolManager>,
    transport: Arc<dyn SnapshotTransport>,
    clock: Arc<dyn Clock>,
    config: ReplicationConfig,
    tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
}

impl ReplicationManager {
    /// Create a manager over the shared deps and standby policy.
    pub fn new(
        zvols: Arc<dyn ZvolManager>,
        transport: Arc<dyn SnapshotTransport>,
        clock: Arc<dyn Clock>,
        config: ReplicationConfig,
    ) -> Self {
        Self {
            zvols,
            transport,
            clock,
            config,
            tasks: Mutex::new(HashMap::new()),
        }
    }

    /// Start replicating a ZVOL if `device_path` is a ZVOL device
    /// (`/dev/zvol/<pool>/<name>`), tracking the loop under `key`. Returns `true`
    /// if a replicator was started.
    ///
    /// Non-ZVOL paths (iSCSI URIs, plain files) are skipped — nothing to
    /// replicate here. Starting again for the same `key` replaces (and aborts)
    /// the prior loop.
    pub async fn start_for_device(&self, key: &str, device_path: &str) -> bool {
        let Some((dataset, zvol_name)) = parse_zvol_device(device_path) else {
            log::debug!("replication: {device_path} is not a ZVOL device; not replicating {key}");
            return false;
        };

        let target = ReplicationTarget::new(
            self.config.standby_host.clone(),
            self.config.standby_user.clone(),
            dataset.clone(),
        );
        let replicator = Arc::new(ZfsReplicator::new(
            zvol_name,
            dataset.clone(),
            self.config.snapshot_prefix.clone(),
            self.zvols.clone(),
            self.transport.clone(),
            target,
            self.clock.clone(),
        ));
        let handle = replicator.spawn(self.config.interval);

        let mut tasks = self.tasks.lock().await;
        if let Some(old) = tasks.insert(key.to_string(), handle) {
            old.abort();
        }
        log::info!(
            "replication: started for {key} ({dataset}) -> {}",
            self.config.standby_host
        );
        true
    }

    /// Stop and drop the replication loop tracked under `key`, if any.
    pub async fn stop(&self, key: &str) {
        if let Some(handle) = self.tasks.lock().await.remove(key) {
            handle.abort();
            log::info!("replication: stopped for {key}");
        }
    }

    /// Number of ZVOLs currently being replicated (introspection / tests).
    pub async fn active_count(&self) -> usize {
        self.tasks.lock().await.len()
    }
}

/// Parse a `/dev/zvol/<pool>/<name>` device path into `(dataset, zvol_name)`,
/// where `dataset` is `<pool>/<name>` and `zvol_name` is `<name>`. Returns
/// `None` for anything that isn't a ZVOL device path.
fn parse_zvol_device(path: &str) -> Option<(String, String)> {
    let rest = path.strip_prefix("/dev/zvol/")?;
    let (pool, name) = rest.split_once('/')?;
    if pool.is_empty() || name.is_empty() {
        return None;
    }
    Some((format!("{pool}/{name}"), name.to_string()))
}

/// A [`ZvolManager`] decorator that replicates ZVOLs it provisions.
///
/// Wrap a storage node's real ZVOL manager with this to tie replication to the
/// ZVOL lifecycle: creating a ZVOL starts a replication loop to the standby;
/// destroying it stops the loop. Every other operation delegates unchanged, so
/// the decorator is a transparent drop-in wherever the storage node builds its
/// [`ZvolManager`].
///
/// The wrapped manager and the [`ReplicationManager`] must share the *same inner
/// ZVOL manager* so the replication loop's snapshots go straight to the real
/// backend rather than recursing back through this decorator.
pub struct ReplicatingZvolManager {
    inner: Arc<dyn ZvolManager>,
    replication: Arc<ReplicationManager>,
}

impl ReplicatingZvolManager {
    /// Wrap `inner` so provisioned ZVOLs are replicated via `replication`.
    pub fn new(inner: Arc<dyn ZvolManager>, replication: Arc<ReplicationManager>) -> Self {
        Self { inner, replication }
    }
}

#[async_trait]
impl ZvolManager for ReplicatingZvolManager {
    async fn create_zvol(&self, name: &str, size_bytes: u64) -> io::Result<String> {
        let device_path = self.inner.create_zvol(name, size_bytes).await?;
        // Begin replicating the freshly provisioned dataset (no-op if the
        // backend didn't return a ZVOL device path, e.g. under the mock).
        self.replication.start_for_device(name, &device_path).await;
        Ok(device_path)
    }

    async fn create_snapshot(&self, zvol_name: &str, snapshot_name: &str) -> io::Result<()> {
        self.inner.create_snapshot(zvol_name, snapshot_name).await
    }

    async fn clone_zvol(&self, snapshot_name: &str, clone_name: &str) -> io::Result<String> {
        self.inner.clone_zvol(snapshot_name, clone_name).await
    }

    async fn rollback_zvol(&self, zvol_name: &str, snapshot_name: &str) -> io::Result<()> {
        self.inner.rollback_zvol(zvol_name, snapshot_name).await
    }

    async fn resize_zvol(&self, zvol_name: &str, new_size_bytes: u64) -> io::Result<()> {
        self.inner.resize_zvol(zvol_name, new_size_bytes).await
    }

    async fn destroy_zvol(&self, name: &str) -> io::Result<()> {
        // Stop replicating before the dataset goes away.
        self.replication.stop(name).await;
        self.inner.destroy_zvol(name).await
    }

    async fn configure_arc_cache_limit(&self) -> io::Result<()> {
        self.inner.configure_arc_cache_limit().await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod zfs_replication_tests {
    use super::*;
    use crate::storage::zfs::MockZvolManager;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex as StdMutex;

    /// Clock the test drives by hand so snapshot labels are deterministic.
    struct FixedClock(AtomicU64);
    impl FixedClock {
        fn new(t: u64) -> Self {
            Self(AtomicU64::new(t))
        }
        fn advance(&self, by: u64) {
            self.0.fetch_add(by, Ordering::SeqCst);
        }
    }
    impl Clock for FixedClock {
        fn now_unix(&self) -> u64 {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// Records every request and can be told to fail.
    #[derive(Default)]
    struct RecordingTransport {
        seen: StdMutex<Vec<TransferRequest>>,
        fail: bool,
    }
    #[async_trait]
    impl SnapshotTransport for RecordingTransport {
        async fn transfer(&self, req: &TransferRequest) -> io::Result<()> {
            if self.fail {
                return Err(io::Error::other("transport down"));
            }
            self.seen.lock().unwrap().push(req.clone());
            Ok(())
        }
    }

    /// Blocks inside `transfer` until released — used to force an overlap.
    struct GatedTransport {
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    #[async_trait]
    impl SnapshotTransport for GatedTransport {
        async fn transfer(&self, _req: &TransferRequest) -> io::Result<()> {
            self.entered.notify_one();
            self.release.notified().await;
            Ok(())
        }
    }

    async fn make_zvols() -> Arc<MockZvolManager> {
        let z = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
        z.create_zvol("vm-abc", 1024).await.unwrap();
        z
    }

    fn target() -> ReplicationTarget {
        ReplicationTarget::new("blade-10.storage", "aether", "tank/vm-abc")
    }

    #[test]
    fn incremental_send_args_use_capital_i_chain() {
        let full = TransferKind::Full {
            snapshot: "repl-1".to_string(),
        };
        assert_eq!(
            full.send_args("tank/vm-abc"),
            vec!["send", "tank/vm-abc@repl-1"]
        );

        let inc = TransferKind::Incremental {
            from: "repl-1".to_string(),
            to: "repl-2".to_string(),
        };
        assert_eq!(
            inc.send_args("tank/vm-abc"),
            vec!["send", "-I", "tank/vm-abc@repl-1", "tank/vm-abc@repl-2"]
        );
    }

    #[tokio::test]
    async fn first_run_is_full_then_subsequent_runs_are_incremental() {
        let transport = Arc::new(RecordingTransport::default());
        let clock = Arc::new(FixedClock::new(100));
        let repl = ZfsReplicator::new(
            "vm-abc",
            "tank/vm-abc",
            "repl",
            make_zvols().await,
            transport.clone(),
            target(),
            clock.clone(),
        );

        let first = repl.replicate_once().await.unwrap();
        assert_eq!(
            first,
            ReplicationReport::Full {
                snapshot: "repl-100".to_string()
            }
        );

        clock.advance(300);
        let second = repl.replicate_once().await.unwrap();
        assert_eq!(
            second,
            ReplicationReport::Incremental {
                from: "repl-100".to_string(),
                to: "repl-400".to_string()
            }
        );

        let seen = transport.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert!(matches!(seen[0].kind, TransferKind::Full { .. }));
        assert!(matches!(seen[1].kind, TransferKind::Incremental { .. }));
        assert_eq!(seen[1].target, target());
    }

    #[tokio::test]
    async fn failed_transfer_keeps_prior_baseline_for_next_run() {
        // Same replicator across a failure then a success: the post-failure run
        // must still be Incremental *from the original baseline* (baseline never
        // advanced on failure), proving RPO is preserved.
        struct FlakyTransport {
            fail_next: std::sync::atomic::AtomicBool,
            seen: StdMutex<Vec<TransferRequest>>,
        }
        #[async_trait]
        impl SnapshotTransport for FlakyTransport {
            async fn transfer(&self, req: &TransferRequest) -> io::Result<()> {
                if self.fail_next.swap(false, Ordering::SeqCst) {
                    return Err(io::Error::other("flaky"));
                }
                self.seen.lock().unwrap().push(req.clone());
                Ok(())
            }
        }

        let clock = Arc::new(FixedClock::new(10));
        let transport = Arc::new(FlakyTransport {
            fail_next: std::sync::atomic::AtomicBool::new(false),
            seen: StdMutex::new(Vec::new()),
        });
        let repl = ZfsReplicator::new(
            "vm-abc",
            "tank/vm-abc",
            "repl",
            make_zvols().await,
            transport.clone(),
            target(),
            clock.clone(),
        );

        // Good baseline at t=10.
        assert_eq!(
            repl.replicate_once().await.unwrap(),
            ReplicationReport::Full {
                snapshot: "repl-10".to_string()
            }
        );

        // Next run fails (t=70): baseline must stay at repl-10.
        transport.fail_next.store(true, Ordering::SeqCst);
        clock.advance(60);
        assert!(repl.replicate_once().await.is_err());

        // Recovery run (t=130): incremental from the ORIGINAL baseline repl-10.
        clock.advance(60);
        assert_eq!(
            repl.replicate_once().await.unwrap(),
            ReplicationReport::Incremental {
                from: "repl-10".to_string(),
                to: "repl-130".to_string()
            }
        );
    }

    #[tokio::test]
    async fn overlapping_run_is_skipped() {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let transport = Arc::new(GatedTransport {
            entered: entered.clone(),
            release: release.clone(),
        });
        let repl = Arc::new(ZfsReplicator::new(
            "vm-abc",
            "tank/vm-abc",
            "repl",
            make_zvols().await,
            transport,
            target(),
            Arc::new(FixedClock::new(1)),
        ));

        // Start a run that parks inside the transport holding the in-flight lock.
        let first = tokio::spawn({
            let repl = repl.clone();
            async move { repl.replicate_once().await }
        });
        entered.notified().await;

        // A second, concurrent tick must be skipped, not stacked.
        let skipped = repl.replicate_once().await.unwrap();
        assert_eq!(skipped, ReplicationReport::SkippedInProgress);

        // Let the first finish; it should have produced the baseline.
        release.notify_one();
        assert!(matches!(
            first.await.unwrap().unwrap(),
            ReplicationReport::Full { .. }
        ));
    }

    #[test]
    fn parse_zvol_device_accepts_zvol_paths_only() {
        assert_eq!(
            parse_zvol_device("/dev/zvol/tank/vm-abc"),
            Some(("tank/vm-abc".to_string(), "vm-abc".to_string()))
        );
        // Non-ZVOL images are not replicated locally.
        assert_eq!(
            parse_zvol_device("iscsi://10.0.0.5/iqn.2024-01.io:target"),
            None
        );
        assert_eq!(parse_zvol_device("/var/lib/aether/rootfs.img"), None);
        assert_eq!(parse_zvol_device("/dev/zvol/tank"), None); // missing volume name
    }

    async fn make_manager() -> ReplicationManager {
        let zvols = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
        zvols.create_zvol("vm-abc", 2048).await.unwrap();
        ReplicationManager::new(
            zvols,
            Arc::new(RecordingTransport::default()),
            Arc::new(FixedClock::new(500)),
            ReplicationConfig::new("blade-10.storage", "aether"),
        )
    }

    #[tokio::test]
    async fn manager_starts_and_stops_replication_for_local_zvol() {
        let mgr = make_manager().await;
        assert_eq!(mgr.active_count().await, 0);

        let started = mgr.start_for_device("vol-1", "/dev/zvol/tank/vm-abc").await;
        assert!(started, "a ZVOL device path should start replication");
        assert_eq!(mgr.active_count().await, 1);

        mgr.stop("vol-1").await;
        assert_eq!(mgr.active_count().await, 0);
    }

    #[tokio::test]
    async fn manager_skips_non_zvol_devices() {
        let mgr = make_manager().await;
        let started = mgr
            .start_for_device("vol-2", "iscsi://10.0.0.5/iqn.2024-01.io:target")
            .await;
        assert!(!started, "non-ZVOL paths have nothing to replicate here");
        assert_eq!(mgr.active_count().await, 0);
    }

    /// Storage backend stub whose `create_zvol` returns a real-looking ZVOL
    /// device path (the mock manager returns a tempfile path, which wouldn't
    /// parse), so the decorator's lifecycle hooks can be exercised.
    struct StubZvols;
    #[async_trait]
    impl ZvolManager for StubZvols {
        async fn create_zvol(&self, name: &str, _size: u64) -> io::Result<String> {
            Ok(format!("/dev/zvol/tank/{name}"))
        }
        async fn create_snapshot(&self, _z: &str, _s: &str) -> io::Result<()> {
            Ok(())
        }
        async fn clone_zvol(&self, _s: &str, _c: &str) -> io::Result<String> {
            Ok(String::new())
        }
        async fn rollback_zvol(&self, _z: &str, _s: &str) -> io::Result<()> {
            Ok(())
        }
        async fn resize_zvol(&self, _z: &str, _n: u64) -> io::Result<()> {
            Ok(())
        }
        async fn destroy_zvol(&self, _n: &str) -> io::Result<()> {
            Ok(())
        }
        async fn configure_arc_cache_limit(&self) -> io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn decorator_replicates_over_zvol_lifecycle() {
        let backend = Arc::new(StubZvols);
        let manager = Arc::new(ReplicationManager::new(
            backend.clone(),
            Arc::new(RecordingTransport::default()),
            Arc::new(FixedClock::new(0)),
            ReplicationConfig::new("blade-10.storage", "aether"),
        ));
        let zvols = ReplicatingZvolManager::new(backend, manager.clone());

        // Provisioning a ZVOL starts its replication loop.
        let path = zvols.create_zvol("vm-abc", 4096).await.unwrap();
        assert_eq!(path, "/dev/zvol/tank/vm-abc");
        assert_eq!(manager.active_count().await, 1);

        // Destroying it stops the loop.
        zvols.destroy_zvol("vm-abc").await.unwrap();
        assert_eq!(manager.active_count().await, 0);
    }
}
