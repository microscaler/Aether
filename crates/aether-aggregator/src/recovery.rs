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
use tokio::sync::Mutex;
use tokio::sync::RwLock;
use tonic::transport::{Channel, ClientTlsConfig};

use aether_auth::proto::aether_node_client::AetherNodeClient;
use aether_auth::proto::aether_storage_client::AetherStorageClient;
use aether_auth::proto::{
    ExecuteVmRequest, ListVMsRequest, ProvisionVolumeRequest, TeardownVmRequest,
};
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
    /// Auction `spec` across the cluster, excluding `excluded_nodes`; return the
    /// winning target, or `None` if no node currently has capacity.
    async fn select_target(
        &self,
        spec: &PlacementRecord,
        excluded_nodes: &[String],
    ) -> Result<Option<PlacementTarget>, String>;
}

/// Observation returned by a successful node runtime operation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DispatchObservation {
    /// Runtime state reported by the node.
    pub state: String,
    /// Runtime diagnostic message.
    pub message: String,
    /// Guest IP when known.
    pub ip_address: String,
    /// Guest MAC when known.
    pub mac_address: String,
}

/// Launches a workload on a node (aetherd `ExecuteVM`).
#[async_trait]
pub trait WorkloadDispatcher: Send + Sync {
    /// Launch `spec` on `target`.
    async fn dispatch(
        &self,
        target: &PlacementTarget,
        spec: &PlacementRecord,
    ) -> Result<DispatchObservation, String>;

    /// Observe one workload on its current node.
    async fn observe(
        &self,
        _target: &PlacementTarget,
        _workload_uuid: &str,
    ) -> Result<DispatchObservation, String> {
        Err("runtime observation is not implemented".to_string())
    }

    /// Tear down one workload on its current node.
    async fn teardown(
        &self,
        _target: &PlacementTarget,
        _spec: &PlacementRecord,
    ) -> Result<bool, String> {
        Err("runtime teardown is not implemented".to_string())
    }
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
    admission: Arc<Mutex<()>>,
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
            admission: Arc::new(Mutex::new(())),
        }
    }

    /// Share the admission lease used by initial placement. This serializes
    /// recovery auctions with new admissions so neither can act on the same
    /// pre-dispatch capacity snapshot.
    pub fn with_admission(mut self, admission: Arc<Mutex<()>>) -> Self {
        self.admission = admission;
        self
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
            let _admission = self.admission.lock().await;
            let uuid = orphan.workload_uuid.clone();
            let anti_affinity_nodes = self
                .placements
                .read()
                .await
                .nodes_in_anti_affinity_group(&orphan.anti_affinity_group);
            let excluded = recovery_exclusions(&orphan, dead_node_id, &anti_affinity_nodes);
            match self.placer.select_target(&orphan, &excluded).await {
                Ok(Some(target)) => match self.dispatcher.dispatch(&target, &orphan).await {
                    Ok(observation) => {
                        let _ = self.placements.write().await.reassign_observed(
                            &uuid,
                            &target.node_id,
                            &target.grpc_endpoint,
                            &observation.ip_address,
                            &observation.mac_address,
                            &observation.message,
                        );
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
    /// Node-local runtime adapter.
    pub runtime_class: String,
    /// Non-secret runtime configuration.
    pub runtime_config_json: Vec<u8>,
    /// Caller-specified nodes that may not host this workload.
    pub excluded_node_ids: Vec<String>,
    /// Optional anti-affinity group.
    pub anti_affinity_group: String,
    /// Infrastructure labels.
    pub labels: HashMap<String, String>,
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
    admission: Arc<Mutex<()>>,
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
            admission: Arc::new(Mutex::new(())),
        }
    }

    /// Use a cluster-controller admission lease shared with recovery.
    pub fn with_admission(mut self, admission: Arc<Mutex<()>>) -> Self {
        self.admission = admission;
        self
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
        // One transaction spans policy evaluation, auction, dispatch, and the
        // placement-ledger commit. This is the single-aggregator equivalent of
        // an admission lease and prevents concurrent requests from both acting
        // on the same pre-dispatch capacity snapshot.
        let _admission = self.admission.lock().await;
        if let Some(existing) = self.placements.read().await.get(&spec.workload_uuid) {
            return Ok(existing.node_id.clone());
        }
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
            node_endpoint: String::new(),
            cpu_request: spec.cpu_request,
            memory_request_bytes: spec.memory_request_bytes,
            disk_request_bytes: spec.disk_request_bytes,
            name: spec.name,
            image_uri,
            mac_address,
            runtime_class: spec.runtime_class,
            runtime_config_json: spec.runtime_config_json,
            excluded_node_ids: spec.excluded_node_ids,
            anti_affinity_group: spec.anti_affinity_group,
            labels: spec.labels,
            ip_address: String::new(),
            message: String::new(),
        };

        let mut excluded_nodes = record.excluded_node_ids.clone();
        excluded_nodes.extend(
            self.placements
                .read()
                .await
                .nodes_in_anti_affinity_group(&record.anti_affinity_group),
        );
        excluded_nodes.sort();
        excluded_nodes.dedup();

        let target = self
            .placer
            .select_target(&record, &excluded_nodes)
            .await?
            .ok_or_else(|| "no node has capacity for workload".to_string())?;

        let observation = self.dispatcher.dispatch(&target, &record).await?;

        record.node_id = target.node_id.clone();
        record.node_endpoint = target.grpc_endpoint;
        record.ip_address = observation.ip_address;
        if !observation.mac_address.is_empty() {
            record.mac_address = observation.mac_address;
        }
        record.message = observation.message;
        self.placements.write().await.record(record);
        Ok(target.node_id)
    }

    /// Return a snapshot of one committed placement.
    pub async fn get(&self, workload_uuid: &str) -> Option<PlacementRecord> {
        self.placements.read().await.get(workload_uuid).cloned()
    }

    /// Rehydrate a previously durable placement without dispatching it again.
    pub async fn restore(&self, placement: PlacementRecord) {
        let mut placements = self.placements.write().await;
        if placements.get(&placement.workload_uuid).is_none() {
            placements.record(placement);
        }
    }

    /// Reconcile one committed placement with the node runtime.
    pub async fn observe(&self, workload_uuid: &str) -> Result<DispatchObservation, String> {
        let record = self
            .get(workload_uuid)
            .await
            .ok_or_else(|| "workload is not placed".to_string())?;
        self.dispatcher
            .observe(&target_for(&record), workload_uuid)
            .await
    }

    /// Observe a committed placement, using idempotent dispatch to repair a
    /// missing node-local runtime registration after daemon restart.
    pub async fn reconcile(&self, workload_uuid: &str) -> Result<DispatchObservation, String> {
        let _admission = self.admission.lock().await;
        let record = self
            .get(workload_uuid)
            .await
            .ok_or_else(|| "workload is not placed".to_string())?;
        match self
            .dispatcher
            .observe(&target_for(&record), workload_uuid)
            .await
        {
            Ok(observation) => Ok(observation),
            Err(observe_error) => {
                let observation = self
                    .dispatcher
                    .dispatch(&target_for(&record), &record)
                    .await
                    .map_err(|dispatch_error| {
                        format!(
                            "observe failed ({observe_error}); idempotent repair failed ({dispatch_error})"
                        )
                    })?;
                let mut updated = record;
                updated.ip_address = observation.ip_address.clone();
                if !observation.mac_address.is_empty() {
                    updated.mac_address = observation.mac_address.clone();
                }
                updated.message = observation.message.clone();
                self.placements.write().await.record(updated);
                Ok(observation)
            }
        }
    }

    /// Tear down a committed placement and remove it from the ledger on success.
    pub async fn delete(&self, workload_uuid: &str) -> Result<bool, String> {
        let _admission = self.admission.lock().await;
        let Some(record) = self.get(workload_uuid).await else {
            return Ok(false);
        };
        let deleted = self
            .dispatcher
            .teardown(&target_for(&record), &record)
            .await?;
        // Both a successful teardown and an authoritative "already absent"
        // response mean the desired deleted state has converged.
        self.placements.write().await.remove(workload_uuid);
        Ok(deleted)
    }
}

fn target_for(record: &PlacementRecord) -> PlacementTarget {
    PlacementTarget {
        node_id: record.node_id.clone(),
        grpc_endpoint: record.node_endpoint.clone(),
    }
}

fn recovery_exclusions(
    record: &PlacementRecord,
    dead_node_id: &str,
    anti_affinity_nodes: &[String],
) -> Vec<String> {
    let mut excluded = record.excluded_node_ids.clone();
    excluded.push(dead_node_id.to_string());
    excluded.extend_from_slice(anti_affinity_nodes);
    excluded.sort();
    excluded.dedup();
    excluded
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
        excluded_nodes: &[String],
    ) -> Result<Option<PlacementTarget>, String> {
        let bids = self
            .scheduler
            .broadcast_bid(
                spec.cpu_request,
                spec.memory_request_bytes,
                spec.disk_request_bytes,
                spec.workload_uuid.clone(),
                spec.runtime_class.clone(),
            )
            .await;

        // Never re-place onto the node we are recovering from.
        let bids: Vec<_> = bids
            .into_iter()
            .filter(|bid| !excluded_nodes.contains(&bid.node_id))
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
    ) -> Result<DispatchObservation, String> {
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
            runtime_class: spec.runtime_class.clone(),
            runtime_config_json: spec.runtime_config_json.clone(),
        });

        let response = client
            .execute_vm(request)
            .await
            .map_err(|e| e.to_string())?
            .into_inner();

        if response.success {
            Ok(DispatchObservation {
                state: "RUNNING".to_string(),
                message: "runtime accepted workload".to_string(),
                ip_address: response.ip_address,
                mac_address: response.mac_address,
            })
        } else {
            Err(format!(
                "ExecuteVM reported failure: {}",
                response.error_message
            ))
        }
    }

    async fn observe(
        &self,
        target: &PlacementTarget,
        workload_uuid: &str,
    ) -> Result<DispatchObservation, String> {
        let mut client = self.client(target, Duration::from_secs(10)).await?;
        let response = client
            .list_v_ms(tonic::Request::new(ListVMsRequest {}))
            .await
            .map_err(|error| error.to_string())?
            .into_inner();
        let vm = response
            .vms
            .into_iter()
            .find(|vm| vm.uuid == workload_uuid)
            .ok_or_else(|| "node runtime does not contain workload".to_string())?;
        Ok(DispatchObservation {
            state: vm.state,
            message: String::new(),
            ip_address: vm.ip_address,
            mac_address: vm.mac_address,
        })
    }

    async fn teardown(
        &self,
        target: &PlacementTarget,
        spec: &PlacementRecord,
    ) -> Result<bool, String> {
        let token = self.token_manager.generate_token(&target.node_id)?;
        let mut client = self.client(target, Duration::from_secs(30)).await?;
        let result = client
            .teardown_vm(tonic::Request::new(TeardownVmRequest {
                token,
                workload_uuid: spec.workload_uuid.clone(),
                runtime_class: spec.runtime_class.clone(),
            }))
            .await;
        match result {
            Ok(response) => Ok(response.into_inner().success),
            Err(status) if status.code() == tonic::Code::NotFound => Ok(false),
            Err(status) => Err(status.to_string()),
        }
    }
}

impl GrpcWorkloadDispatcher {
    async fn client(
        &self,
        target: &PlacementTarget,
        timeout: Duration,
    ) -> Result<AetherNodeClient<Channel>, String> {
        let channel = Channel::from_shared(target.grpc_endpoint.clone())
            .map_err(|error| error.to_string())?
            .tls_config(self.client_tls_config.clone())
            .map_err(|error| error.to_string())?
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout);
        let connected = channel.connect().await.map_err(|error| error.to_string())?;
        Ok(AetherNodeClient::new(connected))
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
            node_endpoint: format!("https://{node}:50052"),
            cpu_request: 2,
            memory_request_bytes: 1024,
            disk_request_bytes: 2048,
            name: format!("vm-{uuid}"),
            image_uri: "iscsi://x/y".to_string(),
            mac_address: "52:54:00:00:00:02".to_string(),
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
            excluded_node_ids: Vec::new(),
            anti_affinity_group: String::new(),
            labels: HashMap::new(),
            ip_address: String::new(),
            message: String::new(),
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
            _excluded_nodes: &[String],
        ) -> Result<Option<PlacementTarget>, String> {
            if self.fail {
                Err("auction failed".to_string())
            } else {
                Ok(self.target.clone())
            }
        }
    }

    struct CapturingPlacer {
        target: PlacementTarget,
        exclusions: StdMutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl WorkloadPlacer for CapturingPlacer {
        async fn select_target(
            &self,
            _spec: &PlacementRecord,
            excluded_nodes: &[String],
        ) -> Result<Option<PlacementTarget>, String> {
            self.exclusions
                .lock()
                .unwrap()
                .push(excluded_nodes.to_vec());
            Ok(Some(self.target.clone()))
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
        ) -> Result<DispatchObservation, String> {
            if self.fail {
                return Err("dispatch failed".to_string());
            }
            self.dispatched
                .lock()
                .unwrap()
                .push(format!("{}->{}", spec.workload_uuid, target.node_id));
            Ok(DispatchObservation {
                state: "RUNNING".to_string(),
                message: "running".to_string(),
                ip_address: "10.20.0.10".to_string(),
                mac_address: spec.mac_address.clone(),
            })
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
    async fn recovery_preserves_explicit_and_anti_affinity_exclusions() {
        let mut orphan = rec("w1", "blade-3");
        orphan.excluded_node_ids = vec!["blade-5".to_string()];
        orphan.anti_affinity_group = "colony-a".to_string();
        let mut peer = rec("w2", "blade-8");
        peer.anti_affinity_group = "colony-a".to_string();
        let placements = registry_with(&[orphan, peer]).await;
        let placer = Arc::new(CapturingPlacer {
            target: target("blade-9"),
            exclusions: StdMutex::new(Vec::new()),
        });
        let svc = RecoveryService::new(
            placements,
            placer.clone(),
            Arc::new(MockDispatcher {
                fail: false,
                dispatched: StdMutex::new(Vec::new()),
            }),
        );

        let outcome = svc.recover_node("blade-3").await;

        assert_eq!(outcome.recovered, vec!["w1".to_string()]);
        assert_eq!(
            placer.exclusions.lock().unwrap().as_slice(),
            &[vec![
                "blade-3".to_string(),
                "blade-5".to_string(),
                "blade-8".to_string(),
            ]]
        );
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
        assert_eq!(
            placements.read().await.workloads_on_node("blade-3").len(),
            1
        );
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
        assert_eq!(
            placements.read().await.workloads_on_node("blade-3").len(),
            1
        );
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
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
            excluded_node_ids: Vec::new(),
            anti_affinity_group: String::new(),
            labels: HashMap::new(),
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
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
            excluded_node_ids: Vec::new(),
            anti_affinity_group: String::new(),
            labels: HashMap::new(),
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
