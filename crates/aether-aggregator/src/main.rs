// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use tonic::transport::Server;

use aether_aggregator::fencing::NodeFencer;
use aether_aggregator::identity::{
    DcopsIpamConfig, DcopsNetworkIdentityProvider, LocalMacAllocator, ManifestClaimPublisher,
    NetworkIdentityProvider,
};
use aether_aggregator::placement::PlacementRegistry;
use aether_aggregator::recovery::{
    AuctionPlacer, GrpcStorageProvisioner, GrpcWorkloadDispatcher, PlacementService,
    RecoveryService, WorkloadDispatcher, WorkloadPlacer,
};
use aether_aggregator::registry::{NodeRegistry, POOL_STORAGE};
use aether_aggregator::scheduler::Scheduler;
use aether_aggregator::workload::{JsonWorkloadStore, WorkloadController, WorkloadStore};
use aether_aggregator::AetherAggregatorImpl;
use aether_auth::mtls::load_runtime_mtls;
use aether_auth::proto::aether_aggregator_server::AetherAggregatorServer;
use aether_auth::token::{load_runtime_token_secret, TokenManager};
use aether_fence::MockChassisManager;

#[tokio::main]
#[allow(clippy::unwrap_used)] // Allowed strictly on entrypoint startup path
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::init();
    let addr: SocketAddr = std::env::var("AETHER_LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:50051".to_string())
        .parse()?;
    println!("Starting Aether Aggregator on {addr}");

    let runtime_tls = load_runtime_mtls("AETHER_NODE_TLS_SERVER_NAME", "aether-node")
        .map_err(std::io::Error::other)?
        .ok_or_else(|| {
            std::io::Error::other("Aether runtime mTLS certificate paths are not configured")
        })?;
    let server_tls_config = runtime_tls.server;
    let client_tls_config = runtime_tls.client;
    let token_manager = Arc::new(TokenManager::new(
        load_runtime_token_secret(true).map_err(std::io::Error::other)?,
    ));
    let registry = Arc::new(RwLock::new(NodeRegistry::new()));

    // Placement registry + HA recovery pipeline. Placements are populated once the
    // place-a-workload flow records them; until then recovery is a safe no-op.
    let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
    let scheduler = Arc::new(Scheduler::new(
        Arc::clone(&registry),
        client_tls_config.clone(),
    ));
    // A single placer + dispatcher serve both initial placement and recovery, so
    // a fenced node's workloads recover through the same path they were placed by.
    let placer: Arc<dyn WorkloadPlacer> = Arc::new(AuctionPlacer::new(
        Arc::clone(&scheduler),
        Arc::clone(&registry),
    ));
    let dispatcher: Arc<dyn WorkloadDispatcher> = Arc::new(GrpcWorkloadDispatcher::new(
        Arc::clone(&token_manager),
        client_tls_config.clone(),
    ));
    let admission = Arc::new(tokio::sync::Mutex::new(()));
    // Dynamic disk provisioning: for any workload placed without an image_uri,
    // the aggregator discovers a storage node from the registry and provisions a
    // volume there. No-op unless such a workload is submitted and a storage node
    // has registered.
    let placement_service = Arc::new(
        PlacementService::new(
            Arc::clone(&placements),
            Arc::clone(&placer),
            Arc::clone(&dispatcher),
            build_identity_provider(),
        )
        .with_admission(Arc::clone(&admission))
        .with_provisioner(Arc::new(GrpcStorageProvisioner::new(
            Arc::clone(&token_manager),
            client_tls_config.clone(),
            Arc::clone(&registry),
        ))),
    );
    let recovery = Arc::new(
        RecoveryService::new(
            Arc::clone(&placements),
            Arc::clone(&placer),
            Arc::clone(&dispatcher),
        )
        .with_admission(admission),
    );

    let workload_state_path = std::env::var("AETHER_WORKLOAD_STATE_PATH")
        .unwrap_or_else(|_| "/var/lib/aether/workloads.json".to_string());
    let workload_store: Arc<dyn WorkloadStore> =
        Arc::new(JsonWorkloadStore::open(workload_state_path).await?);
    let workload_controller = Arc::new(WorkloadController::new(
        Arc::clone(&placement_service),
        workload_store,
    ));

    let reconcile_controller = Arc::clone(&workload_controller);
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
        loop {
            interval.tick().await;
            if let Err(error) = reconcile_controller.reconcile_all().await {
                log::error!("workload reconciliation failed: {error}");
            }
        }
    });

    // Background task: every 3s, prune inactive nodes, fence them out-of-band
    // (STONITH), then re-auction and recover their orphaned workloads.
    let registry_clone = Arc::clone(&registry);
    let recovery_workload_controller = Arc::clone(&workload_controller);
    tokio::spawn(async move {
        // TODO: swap MockChassisManager for HpeIloProvider/DellIdracProvider built
        // from per-chassis out-of-band (iLO/iDRAC) credentials once OOB config is
        // wired. The mock is a safe no-op for development.
        let fencer = NodeFencer::new(Arc::new(MockChassisManager::new()));
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(3));
        loop {
            interval.tick().await;
            // Prune under the write lock, then release it before any await.
            // Snapshot storage-node ids first: storage nodes host no workloads
            // and must never be STONITH'd, so they're excluded from fencing.
            let (pruned, storage_ids) = {
                let mut reg = registry_clone.write().await;
                let storage_ids: std::collections::HashSet<String> = reg
                    .nodes_in_pool(POOL_STORAGE)
                    .into_iter()
                    .map(|n| n.node_id)
                    .collect();
                let pruned = reg.prune_inactive_nodes(std::time::Duration::from_secs(15));
                (pruned, storage_ids)
            };
            let pruned: Vec<String> = pruned
                .into_iter()
                .filter(|id| !storage_ids.contains(id))
                .collect();
            if !pruned.is_empty() {
                log::warn!("Pruned inactive nodes: {:?}", pruned);
                // Fence each dropped node, then recover its workloads elsewhere.
                let fenced = fencer.fence_pruned(&pruned).await;
                for node_id in &fenced {
                    let outcome = recovery.recover_node(node_id).await;
                    for workload_uuid in &outcome.recovered {
                        if let Err(error) = recovery_workload_controller.get(workload_uuid).await {
                            log::error!(
                                "failed to persist recovered workload {workload_uuid}: {error}"
                            );
                        }
                    }
                    if !outcome.recovered.is_empty() {
                        log::warn!(
                            "Recovered {} workload(s) from fenced node {node_id}",
                            outcome.recovered.len()
                        );
                    }
                }
            }
        }
    });

    let aggregator = AetherAggregatorImpl::new(registry, token_manager)
        .with_placement(placement_service)
        .with_workloads(workload_controller);

    Server::builder()
        .tls_config(server_tls_config)?
        .add_service(AetherAggregatorServer::new(aggregator))
        .serve(addr)
        .await?;

    Ok(())
}

/// Select the workload identity provider from the environment.
///
/// If `AETHER_IPAM_MANIFEST_DIR` is set, Aether declares each workload's IP
/// reservation to DCops by writing a `NetBoxIPAddress` manifest into that
/// (git-backed) directory for Flux/Argo to reconcile — the GitOps path. The
/// tenant / DHCP-pool / namespace the reservation is scoped to come from
/// `AETHER_IPAM_TENANT`, `AETHER_IPAM_RANGE`, and `AETHER_IPAM_NAMESPACE`
/// (sensible dev defaults otherwise). With no manifest dir configured, Aether
/// falls back to the dependency-free [`LocalMacAllocator`].
fn build_identity_provider() -> Arc<dyn NetworkIdentityProvider> {
    match std::env::var("AETHER_IPAM_MANIFEST_DIR") {
        Ok(dir) if !dir.is_empty() => {
            let namespace =
                std::env::var("AETHER_IPAM_NAMESPACE").unwrap_or_else(|_| "dcops".to_string());
            let tenant = std::env::var("AETHER_IPAM_TENANT")
                .unwrap_or_else(|_| "datacenter-tenant".to_string());
            let ip_range = std::env::var("AETHER_IPAM_RANGE")
                .unwrap_or_else(|_| "dhcp-pool-range".to_string());
            log::warn!(
                "IPAM: declaring NetBoxIPAddress claims to DCops via manifests in {dir} \
                 (namespace={namespace}, tenant={tenant}, range={ip_range})"
            );
            Arc::new(DcopsNetworkIdentityProvider::new(
                DcopsIpamConfig::new(namespace, tenant, ip_range),
                ManifestClaimPublisher::new(dir),
            ))
        }
        _ => {
            log::warn!("IPAM: no AETHER_IPAM_MANIFEST_DIR set; using local MAC allocator (no DCops claims)");
            Arc::new(LocalMacAllocator)
        }
    }
}
