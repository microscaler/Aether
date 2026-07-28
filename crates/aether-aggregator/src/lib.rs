// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]
#![allow(missing_docs)]

pub mod fencing;
pub mod identity;
pub mod network;
pub mod placement;
pub mod recovery;
pub mod registry;
pub mod scheduler;
pub mod storage;
pub mod tie_breaker;
pub mod workload;

use std::sync::Arc;
use tokio::sync::RwLock;
use tonic::{Request, Response, Status};

use aether_auth::proto::aether_aggregator_server::AetherAggregator;
use aether_auth::proto::{
    DeleteWorkloadRequest, DeleteWorkloadResponse, EnsureWorkloadRequest, GetWorkloadRequest,
    HeartbeatRequest, HeartbeatResponse, PlaceWorkloadRequest, PlaceWorkloadResponse,
    RegisterNodeRequest, RegisterNodeResponse, WorkloadStatus,
};
use aether_auth::token::TokenManager;
use recovery::{PlacementService, WorkloadSpec};
use registry::NodeRegistry;
use workload::WorkloadController;

/// gRPC service implementation for Aether Aggregator.
pub struct AetherAggregatorImpl {
    pub registry: Arc<RwLock<NodeRegistry>>,
    pub token_manager: Arc<TokenManager>,
    /// Placement backend. When `None`, the `PlaceWorkload` RPC reports
    /// `Unimplemented`; set it via [`AetherAggregatorImpl::with_placement`].
    pub placement: Option<Arc<PlacementService>>,
    /// Durable northbound workload controller.
    pub workloads: Option<Arc<WorkloadController>>,
}

impl AetherAggregatorImpl {
    /// Creates a new instance of AetherAggregatorImpl without a placement
    /// backend (`PlaceWorkload` reports `Unimplemented` until one is attached).
    pub fn new(registry: Arc<RwLock<NodeRegistry>>, token_manager: Arc<TokenManager>) -> Self {
        Self {
            registry,
            token_manager,
            placement: None,
            workloads: None,
        }
    }

    /// Attach a placement backend, enabling the `PlaceWorkload` RPC.
    #[must_use]
    pub fn with_placement(mut self, placement: Arc<PlacementService>) -> Self {
        self.placement = Some(placement);
        self
    }

    /// Attach the durable northbound workload controller.
    #[must_use]
    pub fn with_workloads(mut self, workloads: Arc<WorkloadController>) -> Self {
        self.workloads = Some(workloads);
        self
    }

    fn workload_controller(&self) -> Result<&Arc<WorkloadController>, Status> {
        self.workloads
            .as_ref()
            .ok_or_else(|| Status::unimplemented("workload controller not configured"))
    }
}

#[tonic::async_trait]
impl AetherAggregator for AetherAggregatorImpl {
    async fn register_node(
        &self,
        request: Request<RegisterNodeRequest>,
    ) -> Result<Response<RegisterNodeResponse>, Status> {
        let req = request.into_inner();
        let token = self
            .token_manager
            .generate_token(&req.node_id)
            .map_err(Status::internal)?;

        let mut registry = self.registry.write().await;
        registry.register(req.node_id, req.grpc_endpoint, req.pool, token.clone());

        Ok(Response::new(RegisterNodeResponse {
            success: true,
            token,
        }))
    }

    async fn send_heartbeat(
        &self,
        request: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatResponse>, Status> {
        let req = request.into_inner();

        // Validate the ephemeral token
        self.token_manager
            .validate_token(&req.token, &req.node_id)
            .map_err(Status::unauthenticated)?;

        let mut registry = self.registry.write().await;
        registry
            .renew_heartbeat(&req.node_id, &req.token)
            .map_err(Status::invalid_argument)?;

        Ok(Response::new(HeartbeatResponse { success: true }))
    }

    async fn place_workload(
        &self,
        request: Request<PlaceWorkloadRequest>,
    ) -> Result<Response<PlaceWorkloadResponse>, Status> {
        let placement = self
            .placement
            .as_ref()
            .ok_or_else(|| Status::unimplemented("placement backend not configured"))?;

        let req = request.into_inner();
        let workload_uuid = uuid::Uuid::new_v4().to_string();
        let spec = WorkloadSpec {
            workload_uuid: workload_uuid.clone(),
            name: req.name,
            cpu_request: req.cpu_request,
            memory_request_bytes: req.memory_request_bytes,
            disk_request_bytes: req.disk_request_bytes,
            image_uri: req.image_uri,
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
            excluded_node_ids: Vec::new(),
            anti_affinity_group: String::new(),
            labels: std::collections::HashMap::new(),
        };

        match placement.place(spec).await {
            Ok(node_id) => Ok(Response::new(PlaceWorkloadResponse {
                success: true,
                workload_uuid,
                node_id,
                error_message: String::new(),
            })),
            Err(e) => Ok(Response::new(PlaceWorkloadResponse {
                success: false,
                workload_uuid,
                node_id: String::new(),
                error_message: e,
            })),
        }
    }

    async fn ensure_workload(
        &self,
        request: Request<EnsureWorkloadRequest>,
    ) -> Result<Response<WorkloadStatus>, Status> {
        let status = self
            .workload_controller()?
            .ensure(request.into_inner())
            .await?;
        Ok(Response::new(status))
    }

    async fn get_workload(
        &self,
        request: Request<GetWorkloadRequest>,
    ) -> Result<Response<WorkloadStatus>, Status> {
        let status = self
            .workload_controller()?
            .get(&request.into_inner().workload_uuid)
            .await?;
        Ok(Response::new(status))
    }

    async fn delete_workload(
        &self,
        request: Request<DeleteWorkloadRequest>,
    ) -> Result<Response<DeleteWorkloadResponse>, Status> {
        let deleted = self
            .workload_controller()?
            .delete(&request.into_inner().workload_uuid)
            .await?;
        Ok(Response::new(DeleteWorkloadResponse { deleted }))
    }
}
