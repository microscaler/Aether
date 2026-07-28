// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! HA recovery: re-auction and re-launch the workloads orphaned by a fenced node.
//!
//! When a node is fenced (see [`crate::fencing`]), its recorded workloads
//! ([`crate::placement`]) must be re-placed. [`RecoveryService`] drives that:
//! for each orphan it runs a fresh reverse-bid auction (excluding the dead node),
//! dispatches the workload to the new winner, and updates the placement record.
//!
//! The auction and the dispatch are abstracted behind [`WorkloadPlacer`] and
//! [`WorkloadDispatcher`] so the orchestration is fully unit-testable with mocks;
//! the production impls ([`AuctionPlacer`], [`GrpcWorkloadDispatcher`]) are thin
//! wrappers over the existing [`crate::scheduler::Scheduler`] and aetherd's
//! `ExecuteVM` RPC.

use crate::identity::NetworkIdentityProvider;
use crate::placement::{PlacementRecord, PlacementRegistry};
use crate::registry::{NodeRegistry, POOL_STORAGE};
use crate::scheduler::Scheduler;
use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;
use tonic::transport::{Channel, ClientTlsConfig};

use aether_auth::proto::aether_node_client::AetherNodeClient;
use aether_auth::proto::aether_storage_client::AetherStorageClient;
use aether_auth::proto::{ExecuteVmRequest, ProvisionVolumeRequest};
use aether_auth::token::TokenManager;

/// A node selected by an auction to (re)host a workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlacementTarget {
    /// Winning node id.
    pub node_id: String,
    /// The node's gRPC endpoint (for dispatch).
    pub grpc_endpoint: String,
}

/// Chooses a node to (re)place a workload on, via the reverse-bid auction.
#[async_trait]
pub trait WorkloadPlacer: Send + Sync {
    /// Auction `spec` across the cluster, excluding `exclude_node`; return the
    /// winning target, or `None` if no node currently has capacity.
    async fn select_target(
        &self,
        spec: &PlacementRecord,
        exclude_node: &str,
    ) -> Result<Option<PlacementTarget>, String>;
}

/// Launches a workload on a node (aetherd `ExecuteVM`).
#[async_trait]
pub trait WorkloadDispatcher: Send + Sync {
    /// Launch `spec` on `target`.
    async fn dispatch(&self, target: &PlacementTarget, spec: &PlacementRecord)
        -> Result<(), String>;
}

/// Provisions a network-attached disk for a workload on a storage node
/// (`AetherStorage.ProvisionVolume`), returning the `image_uri` to boot from.
#[async_trait]
pub trait StorageProvisioner: Send + Sync {
    /// Provision a `size_bytes` disk named `name`; returns its image URI (e.g.
    /// `iscsi://<portal>/<iqn>`). Must be idempotent for a given `name` so a
    /// retried placement reuses the same volume rather than leaking a new one.
    async fn provision(&self, name: &str, size_bytes: i64) -> Result<String, String>;
}

/// Summary of a recovery pass over one fenced node's orphaned workloads.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RecoveryOutcome {
    /// Workloads successfully re-placed (placement updated to the new node).
    pub recovered: Vec<String>,
    /// Workloads with no node currently able to host them.
    pub no_capacity: Vec<String>,
    /// Workloads whose re-auction or dispatch failed.
    pub failed: Vec<String>,
}

/// Re-auctions and re-launches the workloads orphaned by a fenced node.
pub struct RecoveryService {
    placements: Arc<RwLock<PlacementRegistry>>,
    placer: Arc<dyn WorkloadPlacer>,
    dispatcher: Arc<dyn WorkloadDispatcher>,
}

impl RecoveryService {
    /// Create a recovery service over the given placement registry, placer, and
    /// dispatcher.
    pub fn new(
        placements: Arc<RwLock<PlacementRegistry>>,
        placer: Arc<dyn WorkloadPlacer>,
        dispatcher: Arc<dyn WorkloadDispatcher>,
    ) -> Self {
        Self {
            placements,
            placer,
            dispatcher,
        }
    }

    /// Recover every workload orphaned by `dead_node_id`. Best-effort: a failure
    /// on one workload does not stop recovery of the others.
    pub async fn recover_node(&self, dead_node_id: &str) -> RecoveryOutcome {
        // Snapshot the orphans, releasing the read lock before any await.
        let orphans = {
            let reg = self.placements.read().await;
            reg.workloads_on_node(dead_node_id)
        };

        let mut outcome = RecoveryOutcome::default();
        for orphan in orphans {
            let uuid = orphan.workload_uuid.clone();
            match self.placer.select_target(&orphan, dead_node_id).await {
                Ok(Some(target)) => match self.dispatcher.dispatch(&target, &orphan).await {
                    Ok(()) => {
                        let _ = self
                            .placements
                            .write()
                            .await
                            .reassign(&uuid, &target.node_id);
                        log::warn!("Recovered workload {uuid} onto {}", target.node_id);
                        outcome.recovered.push(uuid);
                    }
                    Err(e) => {
                        log::error!("Dispatch failed re-placing {uuid}: {e}");
                        outcome.failed.push(uuid);
                    }
                },
                Ok(None) => {
                    log::error!("No capacity to recover workload {uuid}");
                    outcome.no_capacity.push(uuid);
                }
                Err(e) => {
                    log::error!("Re-auction failed for workload {uuid}: {e}");
                    outcome.failed.push(uuid);
                }
            }
        }
        outcome
    }
}

/// A new workload to place: the request spec the auction and dispatch consume.
#[derive(Debug, Clone)]
pub struct WorkloadSpec {
    /// Stable workload identifier.
    pub workload_uuid: String,
    /// Human-readable workload name.
    pub name: String,
    /// Requested vCPUs.
    pub cpu_request: i32,
    /// Requested memory in bytes.
    pub memory_request_bytes: i64,
    /// Requested disk in bytes.
    pub disk_request_bytes: i64,
    /// Backing image URI.
    pub image_uri: String,
}

/// Places new workloads: auction → dispatch → record. Shares the placer,
/// dispatcher, and registry with [`RecoveryService`], so a fenced node's
/// workloads recover through exactly the same path they were first placed by.
pub struct PlacementService {
    placements: Arc<RwLock<PlacementRegistry>>,
    placer: Arc<dyn WorkloadPlacer>,
    dispatcher: Arc<dyn WorkloadDispatcher>,
    identity: Arc<dyn NetworkIdentityProvider>,
    provisioner: Option<Arc<dyn StorageProvisioner>>,
}

impl PlacementService {
    /// Create a placement service.
    pub fn new(
        placements: Arc<RwLock<PlacementRegistry>>,
        placer: Arc<dyn WorkloadPlacer>,
        dispatcher: Arc<dyn WorkloadDispatcher>,
        identity: Arc<dyn NetworkIdentityProvider>,
    ) -> Self {
        Self {
            placements,
            placer,
            dispatcher,
            identity,
            provisioner: None,
        }
    }

    /// Attach a storage provisioner. When set, [`Self::place`] provisions a disk
    /// for any workload submitted without an `image_uri`. Builder-style so
    /// existing callers need no changes.
    pub fn with_provisioner(mut self, provisioner: Arc<dyn StorageProvisioner>) -> Self {
        self.provisioner = Some(provisioner);
        self
    }

    /// Place a new workload: (optionally provision a disk), auction across the
    /// cluster, dispatch to the winner, and record the placement. Returns the
    /// winning node id.
    pub async fn place(&self, spec: WorkloadSpec) -> Result<String, String> {
        // If the caller didn't supply a disk and a provisioner is configured,
        // provision one on a storage node and boot from the returned URI. Keyed
        // on the workload uuid so a retried placement reuses the same volume.
        let image_uri = if spec.image_uri.is_empty() {
            match &self.provisioner {
                Some(provisioner) => {
                    provisioner
                        .provision(&spec.workload_uuid, spec.disk_request_bytes)
                        .await?
                }
                None => spec.image_uri.clone(),
            }
        } else {
            spec.image_uri.clone()
        };

        // Reserve the VM's stable MAC before placement; recovery replays it so
        // DCops hands the re-launched VM back its original IP.
        let mac_address = self.identity.reserve_mac(&spec.workload_uuid).await?;
        let mut record = PlacementRecord {
            workload_uuid: spec.workload_uuid,
            node_id: String::new(),
            cpu_request: spec.cpu_request,
            memory_request_bytes: spec.memory_request_bytes,
            disk_request_bytes: spec.disk_request_bytes,
            name: spec.name,
            image_uri,
            mac_address,
        };

        let target = self
            .placer
            .select_target(&record, "")
            .await?
            .ok_or_else(|| "no node has capacity for workload".to_string())?;

        self.dispatcher.dispatch(&target, &record).await?;

        record.node_id = target.node_id.clone();
        self.placements.write().await.record(record);
        Ok(target.node_id)
    }
}

/// Production [`WorkloadPlacer`] backed by the reverse-bid [`Scheduler`].
pub struct AuctionPlacer {
    scheduler: Arc<Scheduler>,
    registry: Arc<RwLock<NodeRegistry>>,
}

impl AuctionPlacer {
    /// Create an auction-backed placer.
    pub fn new(scheduler: Arc<Scheduler>, registry: Arc<RwLock<NodeRegistry>>) -> Self {
        Self {
            scheduler,
            registry,
        }
    }
}

#[async_trait]
impl WorkloadPlacer for AuctionPlacer {
    async fn select_target(
        &self,
        spec: &PlacementRecord,
        exclude_node: &str,
    ) -> Result<Option<PlacementTarget>, String> {
        let bids = self
            .scheduler
            .broadcast_bid(
                spec.cpu_request,
                spec.memory_request_bytes,
                spec.disk_request_bytes,
                spec.workload_uuid.clone(),
            )
            .await;

        // Never re-place onto the node we are recovering from.
        let bids: Vec<_> = bids
            .into_iter()
            .filter(|b| b.node_id != exclude_node)
            .collect();

        let winner = self
            .scheduler
            .select_winner(&bids, &HashMap::new(), &HashMap::new())?;

        match winner {
            Some(bid) => {
                let endpoint = {
                    let reg = self.registry.read().await;
                    reg.get_active_nodes()
                        .into_iter()
                        .find(|n| n.node_id == bid.node_id)
                        .map(|n| n.grpc_endpoint)
                };
                Ok(endpoint.map(|grpc_endpoint| PlacementTarget {
                    node_id: bid.node_id,
                    grpc_endpoint,
                }))
            }
            None => Ok(None),
        }
    }
}

/// Production [`WorkloadDispatcher`] that launches a workload via aetherd's
/// `ExecuteVM` RPC over mTLS.
pub struct GrpcWorkloadDispatcher {
    token_manager: Arc<TokenManager>,
    client_tls_config: ClientTlsConfig,
}

impl GrpcWorkloadDispatcher {
    /// Create a gRPC dispatcher.
    pub fn new(token_manager: Arc<TokenManager>, client_tls_config: ClientTlsConfig) -> Self {
        Self {
            token_manager,
            client_tls_config,
        }
    }
}

#[async_trait]
impl WorkloadDispatcher for GrpcWorkloadDispatcher {
    async fn dispatch(
        &self,
        target: &PlacementTarget,
        spec: &PlacementRecord,
    ) -> Result<(), String> {
        let token = self.token_manager.generate_token(&target.node_id)?;

        let channel = Channel::from_shared(target.grpc_endpoint.clone())
            .map_err(|e| e.to_string())?
            .tls_config(self.client_tls_config.clone())
            .map_err(|e| e.to_string())?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(10));
        let connected = channel.connect().await.map_err(|e| e.to_string())?;
        let mut client = AetherNodeClient::new(connected);

        let request = tonic::Request::new(ExecuteVmRequest {
            token,
            workload_uuid: spec.workload_uuid.clone(),
            name: spec.name.clone(),
            cpu_limit: spec.cpu_request,
            memory_limit_bytes: spec.memory_request_bytes,
            image_uri: spec.image_uri.clone(),
            mac_address: spec.mac_address.clone(),
        });

        let response = client
            .execute_vm(request)
            .await
            .map_err(|e| e.to_string())?
            .into_inner();

        if response.success {
            Ok(())
        } else {
            Err(format!("ExecuteVM reported failure: {}", response.error_message))
        }
    }
}

/// Production [`StorageProvisioner`] that discovers a storage node from the
/// [`NodeRegistry`] (pool [`POOL_STORAGE`]) and provisions a disk via its
/// `AetherStorage.ProvisionVolume` RPC over mTLS. Discovery is dynamic, so
/// storage nodes can register and drop out without reconfiguring the aggregator.
pub struct GrpcStorageProvisioner {
    token_manager: Arc<TokenManager>,
    client_tls_config: ClientTlsConfig,
    registry: Arc<RwLock<NodeRegistry>>,
}

impl GrpcStorageProvisioner {
    /// Create a registry-backed provisioner.
    pub fn new(
        token_manager: Arc<TokenManager>,
        client_tls_config: ClientTlsConfig,
        registry: Arc<RwLock<NodeRegistry>>,
    ) -> Self {
        Self {
            token_manager,
            client_tls_config,
            registry,
        }
    }
}

#[async_trait]
impl StorageProvisioner for GrpcStorageProvisioner {
    async fn provision(&self, name: &str, size_bytes: i64) -> Result<String, String> {
        // Resolve a storage node from the registry at provision time.
        let node = {
            let reg = self.registry.read().await;
            reg.pick_in_pool(POOL_STORAGE)
        }
        .ok_or_else(|| "no storage node is registered".to_string())?;

        // Mint an attestation token for the resolved node (shared-secret HMAC,
        // validated on the storage node side against its own node id).
        let token = self.token_manager.generate_token(&node.node_id)?;

        let channel = Channel::from_shared(node.grpc_endpoint.clone())
            .map_err(|e| e.to_string())?
            .tls_config(self.client_tls_config.clone())
            .map_err(|e| e.to_string())?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(30));
        let connected = channel.connect().await.map_err(|e| e.to_string())?;
        let mut client = AetherStorageClient::new(connected);

        let response = client
            .provision_volume(tonic::Request::new(ProvisionVolumeRequest {
                token,
                name: name.to_string(),
                size_bytes,
            }))
            .await
            .map_err(|e| e.to_string())?
            .into_inner();

        if response.success {
            Ok(response.iscsi_uri)
        } else {
            Err(format!(
                "ProvisionVolume reported failure: {}",
                response.error_message
            ))
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::identity::LocalMacAllocator;
    use std::sync::Mutex as StdMutex;

    fn rec(uuid: &str, node: &str) -> PlacementRecord {
        PlacementRecord {
            workload_uuid: uuid.to_string(),
            node_id: node.to_string(),
            cpu_request: 2,
            memory_request_bytes: 1024,
            disk_request_bytes: 2048,
            name: format!("vm-{uuid}"),
            image_uri: "iscsi://x/y".to_string(),
            mac_address: "52:54:00:00:00:02".to_string(),
        }
    }

    /// Placer that always returns the same (optional) target, or errors.
    struct MockPlacer {
        target: Option<PlacementTarget>,
        fail: bool,
    }

    #[async_trait]
    impl WorkloadPlacer for MockPlacer {
        async fn select_target(
            &self,
            _spec: &PlacementRecord,
            _exclude_node: &str,
        ) -> Result<Option<PlacementTarget>, String> {
            if self.fail {
                Err("auction failed".to_string())
            } else {
                Ok(self.target.clone())
            }
        }
    }

    /// Dispatcher that records what it launched, or errors.
    struct MockDispatcher {
        fail: bool,
        dispatched: StdMutex<Vec<String>>,
    }

    #[async_trait]
    impl WorkloadDispatcher for MockDispatcher {
        async fn dispatch(
            &self,
            target: &PlacementTarget,
            spec: &PlacementRecord,
        ) -> Result<(), String> {
            if self.fail {
                return Err("dispatch failed".to_string());
            }
            self.dispatched
                .lock()
                .unwrap()
                .push(format!("{}->{}", spec.workload_uuid, target.node_id));
            Ok(())
        }
    }

    fn target(node: &str) -> PlacementTarget {
        PlacementTarget {
            node_id: node.to_string(),
            grpc_endpoint: format!("https://{node}:50052"),
        }
    }

    async fn registry_with(records: &[PlacementRecord]) -> Arc<RwLock<PlacementRegistry>> {
        let reg = Arc::new(RwLock::new(PlacementRegistry::new()));
        {
            let mut w = reg.write().await;
            for r in records {
                w.record(r.clone());
            }
        }
        reg
    }

    #[tokio::test]
    async fn recovers_all_orphans_and_reassigns_placement() {
        let placements = registry_with(&[rec("w1", "blade-3"), rec("w2", "blade-3")]).await;
        let dispatcher = Arc::new(MockDispatcher {
            fail: false,
            dispatched: StdMutex::new(Vec::new()),
        });
        let svc = RecoveryService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-9")),
                fail: false,
            }),
            dispatcher.clone(),
        );

        let mut outcome = svc.recover_node("blade-3").await;
        outcome.recovered.sort();
        assert_eq!(outcome.recovered, vec!["w1".to_string(), "w2".to_string()]);
        assert!(outcome.no_capacity.is_empty());
        assert!(outcome.failed.is_empty());

        // Both dispatched, and both placements moved to blade-9.
        assert_eq!(dispatcher.dispatched.lock().unwrap().len(), 2);
        let reg = placements.read().await;
        assert!(reg.workloads_on_node("blade-3").is_empty());
        assert_eq!(reg.workloads_on_node("blade-9").len(), 2);
    }

    #[tokio::test]
    async fn no_capacity_leaves_placement_untouched() {
        let placements = registry_with(&[rec("w1", "blade-3")]).await;
        let svc = RecoveryService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: None,
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
        );

        let outcome = svc.recover_node("blade-3").await;
        assert_eq!(outcome.no_capacity, vec!["w1".to_string()]);
        assert!(outcome.recovered.is_empty());
        // Still recorded on the (dead) node — nothing was moved.
        assert_eq!(placements.read().await.workloads_on_node("blade-3").len(), 1);
    }

    #[tokio::test]
    async fn dispatch_failure_does_not_reassign() {
        let placements = registry_with(&[rec("w1", "blade-3")]).await;
        let svc = RecoveryService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-9")),
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: true,
                dispatched: StdMutex::new(Vec::new()),
            }),
        );

        let outcome = svc.recover_node("blade-3").await;
        assert_eq!(outcome.failed, vec!["w1".to_string()]);
        // Placement unchanged: the workload is still recorded on blade-3.
        assert_eq!(placements.read().await.workloads_on_node("blade-3").len(), 1);
    }

    #[tokio::test]
    async fn auction_error_is_recorded_as_failed() {
        let placements = registry_with(&[rec("w1", "blade-3")]).await;
        let svc = RecoveryService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: None,
                fail: true,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
        );

        let outcome = svc.recover_node("blade-3").await;
        assert_eq!(outcome.failed, vec!["w1".to_string()]);
    }

    #[tokio::test]
    async fn no_orphans_is_a_noop() {
        let placements = registry_with(&[rec("w1", "blade-3")]).await;
        let svc = RecoveryService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-9")),
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
        );

        // A different node with no recorded workloads.
        let outcome = svc.recover_node("blade-16").await;
        assert_eq!(outcome, RecoveryOutcome::default());
    }

    fn spec(uuid: &str) -> WorkloadSpec {
        WorkloadSpec {
            workload_uuid: uuid.to_string(),
            name: format!("vm-{uuid}"),
            cpu_request: 2,
            memory_request_bytes: 1024,
            disk_request_bytes: 2048,
            image_uri: "iscsi://x/y".to_string(),
        }
    }

    #[tokio::test]
    async fn place_records_placement_on_the_winner() {
        let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
        let svc = PlacementService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-5")),
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
            Arc::new(LocalMacAllocator),
        );

        let node = svc.place(spec("w1")).await.unwrap();
        assert_eq!(node, "blade-5");

        let reg = placements.read().await;
        assert_eq!(reg.get("w1").unwrap().node_id, "blade-5");
        assert_eq!(reg.workloads_on_node("blade-5").len(), 1);
    }

    #[tokio::test]
    async fn place_without_capacity_records_nothing() {
        let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
        let svc = PlacementService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: None,
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
            Arc::new(LocalMacAllocator),
        );

        assert!(svc.place(spec("w1")).await.is_err());
        assert!(placements.read().await.is_empty());
    }

    #[tokio::test]
    async fn place_dispatch_failure_records_nothing() {
        let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
        let svc = PlacementService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-5")),
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: true,
                dispatched: StdMutex::new(Vec::new()),
            }),
            Arc::new(LocalMacAllocator),
        );

        assert!(svc.place(spec("w1")).await.is_err());
        assert!(placements.read().await.is_empty());
    }

    /// Provisioner that returns a fixed URI and records its calls.
    struct MockProvisioner {
        uri: String,
        calls: StdMutex<Vec<(String, i64)>>,
    }

    #[async_trait]
    impl StorageProvisioner for MockProvisioner {
        async fn provision(&self, name: &str, size_bytes: i64) -> Result<String, String> {
            self.calls
                .lock()
                .unwrap()
                .push((name.to_string(), size_bytes));
            Ok(self.uri.clone())
        }
    }

    fn diskless_spec(uuid: &str) -> WorkloadSpec {
        WorkloadSpec {
            workload_uuid: uuid.to_string(),
            name: format!("vm-{uuid}"),
            cpu_request: 2,
            memory_request_bytes: 1024,
            disk_request_bytes: 4096,
            image_uri: String::new(),
        }
    }

    #[tokio::test]
    async fn place_provisions_disk_when_image_uri_absent() {
        let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
        let provisioner = Arc::new(MockProvisioner {
            uri: "iscsi://10.0.11.9:3260/iqn.2025-01.io.microscaler:w1".to_string(),
            calls: StdMutex::new(Vec::new()),
        });
        let svc = PlacementService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-9")),
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
            Arc::new(LocalMacAllocator),
        )
        .with_provisioner(provisioner.clone());

        let node = svc.place(diskless_spec("w1")).await.unwrap();
        assert_eq!(node, "blade-9");

        // Provisioner was asked for a disk keyed on the workload uuid + size.
        assert_eq!(
            provisioner.calls.lock().unwrap().as_slice(),
            &[("w1".to_string(), 4096)]
        );
        // The recorded placement boots from the provisioned URI.
        let reg = placements.read().await;
        assert_eq!(
            reg.get("w1").unwrap().image_uri,
            "iscsi://10.0.11.9:3260/iqn.2025-01.io.microscaler:w1"
        );
    }

    #[tokio::test]
    async fn place_keeps_supplied_image_uri_and_skips_provisioning() {
        let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
        let provisioner = Arc::new(MockProvisioner {
            uri: "iscsi://should/not/be/used".to_string(),
            calls: StdMutex::new(Vec::new()),
        });
        let svc = PlacementService::new(
            placements.clone(),
            Arc::new(MockPlacer {
                target: Some(target("blade-9")),
                fail: false,
            }),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
            Arc::new(LocalMacAllocator),
        )
        .with_provisioner(provisioner.clone());

        // spec() supplies image_uri "iscsi://x/y".
        svc.place(spec("w2")).await.unwrap();

        assert!(
            provisioner.calls.lock().unwrap().is_empty(),
            "provisioner must not be called when an image_uri is supplied"
        );
        let reg = placements.read().await;
        assert_eq!(reg.get("w2").unwrap().image_uri, "iscsi://x/y");
    }

    #[tokio::test]
    async fn grpc_provisioner_errors_when_no_storage_node_registered() {
        use aether_auth::mtls::{create_client_tls_config, test_pki::generate_test_creds};

        let creds = generate_test_creds().unwrap();
        let tls = create_client_tls_config(
            &creds.ca_cert,
            &creds.client_cert,
            &creds.client_key,
            "localhost",
        );
        let registry = Arc::new(RwLock::new(NodeRegistry::new()));
        let token_manager = Arc::new(TokenManager::new(b"secret".to_vec()));
        let provisioner = GrpcStorageProvisioner::new(token_manager, tls, registry);

        // With no STORAGE node registered, discovery fails before any network I/O.
        let err = provisioner.provision("vm-x", 1024).await.unwrap_err();
        assert!(err.contains("no storage node"), "unexpected error: {err}");
    }
}
