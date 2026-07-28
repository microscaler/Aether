// Enforce JSF rules and safety lints.
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::RwLock;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::Server;

use aether_aggregator::identity::LocalMacAllocator;
use aether_aggregator::placement::{PlacementRecord, PlacementRegistry};
use aether_aggregator::recovery::{
    DispatchObservation, PlacementService, PlacementTarget, WorkloadDispatcher, WorkloadPlacer,
};
use aether_aggregator::registry::NodeRegistry;
use aether_aggregator::workload::{MemoryWorkloadStore, WorkloadController, WorkloadStore};
use aether_aggregator::AetherAggregatorImpl;
use aether_auth::proto::aether_aggregator_client::AetherAggregatorClient;
use aether_auth::proto::aether_aggregator_server::AetherAggregatorServer;
use aether_auth::proto::{
    DeleteWorkloadRequest, EnsureWorkloadRequest, GetWorkloadRequest, WorkloadPhase,
};
use aether_auth::token::TokenManager;

struct FixedPlacer;

#[async_trait]
impl WorkloadPlacer for FixedPlacer {
    async fn select_target(
        &self,
        _spec: &PlacementRecord,
        _excluded_nodes: &[String],
    ) -> Result<Option<PlacementTarget>, String> {
        Ok(Some(PlacementTarget {
            node_id: "blade-7".to_string(),
            grpc_endpoint: "https://blade-7:50052".to_string(),
        }))
    }
}

#[derive(Default)]
struct ContractDispatcher {
    dispatches: AtomicUsize,
    deletions: AtomicUsize,
}

#[async_trait]
impl WorkloadDispatcher for ContractDispatcher {
    async fn dispatch(
        &self,
        _target: &PlacementTarget,
        spec: &PlacementRecord,
    ) -> Result<DispatchObservation, String> {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
        Ok(DispatchObservation {
            state: "RUNNING".to_string(),
            message: "running".to_string(),
            ip_address: "10.20.0.17".to_string(),
            mac_address: spec.mac_address.clone(),
        })
    }

    async fn observe(
        &self,
        _target: &PlacementTarget,
        _workload_uuid: &str,
    ) -> Result<DispatchObservation, String> {
        Ok(DispatchObservation {
            state: "RUNNING".to_string(),
            message: "observed running".to_string(),
            ip_address: "10.20.0.17".to_string(),
            mac_address: String::new(),
        })
    }

    async fn teardown(
        &self,
        _target: &PlacementTarget,
        _spec: &PlacementRecord,
    ) -> Result<bool, String> {
        self.deletions.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

fn request() -> EnsureWorkloadRequest {
    EnsureWorkloadRequest {
        workload_uuid: "swarm-1".to_string(),
        name: "swarm-1".to_string(),
        cpu_limit: 2,
        memory_limit_bytes: 2 * 1024 * 1024 * 1024,
        disk_limit_bytes: 32 * 1024 * 1024 * 1024,
        image_uri: "ghcr.io/microscaler/cylon-rootfs-ubuntu:latest".to_string(),
        runtime_class: "cylon-far".to_string(),
        runtime_config_json: br#"{
            "workspace_project":"cylon",
            "workspace_git_url":"https://github.com/microscaler/cylon.git",
            "workspace_branch":"main"
        }"#
        .to_vec(),
        excluded_node_ids: Vec::new(),
        anti_affinity_group: String::new(),
        labels: HashMap::from([(
            "app.kubernetes.io/managed-by".to_string(),
            "cylon".to_string(),
        )]),
    }
}

#[tokio::test]
async fn cylon_northbound_contract_is_idempotent_and_stable(
) -> Result<(), Box<dyn std::error::Error>> {
    let dispatcher = Arc::new(ContractDispatcher::default());
    let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
    let placement = Arc::new(PlacementService::new(
        placements,
        Arc::new(FixedPlacer),
        dispatcher.clone(),
        Arc::new(LocalMacAllocator),
    ));
    let store: Arc<dyn WorkloadStore> = Arc::new(MemoryWorkloadStore::default());
    let controller = Arc::new(WorkloadController::new(Arc::clone(&placement), store));
    let service = AetherAggregatorImpl::new(
        Arc::new(RwLock::new(NodeRegistry::new())),
        Arc::new(TokenManager::new(b"contract-test-secret".to_vec())),
    )
    .with_placement(placement)
    .with_workloads(controller);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let server = tokio::spawn(async move {
        Server::builder()
            .add_service(AetherAggregatorServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
    });
    let mut client = AetherAggregatorClient::connect(format!("http://{address}")).await?;

    let first = client
        .ensure_workload(tonic::Request::new(request()))
        .await?
        .into_inner();
    let second = client
        .ensure_workload(tonic::Request::new(request()))
        .await?
        .into_inner();
    let observed = client
        .get_workload(tonic::Request::new(GetWorkloadRequest {
            workload_uuid: "swarm-1".to_string(),
        }))
        .await?
        .into_inner();

    assert_eq!(first.phase, WorkloadPhase::Running as i32);
    assert_eq!(first.provider_id, "aether://workloads/swarm-1");
    assert_eq!(second.provider_id, first.provider_id);
    assert_eq!(observed.active_node_id, "blade-7");
    assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 1);

    let deleted = client
        .delete_workload(tonic::Request::new(DeleteWorkloadRequest {
            workload_uuid: "swarm-1".to_string(),
        }))
        .await?
        .into_inner();
    assert!(deleted.deleted);
    assert_eq!(dispatcher.deletions.load(Ordering::SeqCst), 1);

    server.abort();
    Ok(())
}
