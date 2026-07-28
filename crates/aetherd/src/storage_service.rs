// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! gRPC service for the storage-node role.
//!
//! Wraps a [`crate::storage::node::StorageNode`] behind the `AetherStorage`
//! service so the aggregator (or an operator) can provision and de-provision
//! network-attached VM disks over mTLS. Provisioning returns the
//! `iscsi://<portal>/<iqn>` URI a workload is then placed with.

use std::sync::Arc;
use tonic::{Request, Response, Status};

use aether_auth::proto::aether_storage_server::AetherStorage;
use aether_auth::proto::{
    DeprovisionVolumeRequest, DeprovisionVolumeResponse, ProvisionVolumeRequest,
    ProvisionVolumeResponse,
};
use aether_auth::token::TokenManager;

use crate::storage::node::StorageNode;

/// `AetherStorage` gRPC service backed by a [`StorageNode`].
pub struct AetherStorageImpl {
    /// This storage node's id (tokens are validated against it).
    pub node_id: String,
    /// Verifier for attestation tokens.
    pub token_manager: Arc<TokenManager>,
    /// The provisioning backend.
    pub storage: Arc<StorageNode>,
}

impl AetherStorageImpl {
    /// Create the service over a node id, token manager, and storage backend.
    pub fn new(
        node_id: String,
        token_manager: Arc<TokenManager>,
        storage: Arc<StorageNode>,
    ) -> Self {
        Self {
            node_id,
            token_manager,
            storage,
        }
    }
}

#[tonic::async_trait]
impl AetherStorage for AetherStorageImpl {
    async fn provision_volume(
        &self,
        request: Request<ProvisionVolumeRequest>,
    ) -> Result<Response<ProvisionVolumeResponse>, Status> {
        let req = request.into_inner();
        self.token_manager
            .validate_token(&req.token, &self.node_id)
            .map_err(Status::unauthenticated)?;

        match self
            .storage
            .provision_volume(&req.name, req.size_bytes as u64)
            .await
        {
            Ok(handle) => Ok(Response::new(ProvisionVolumeResponse {
                success: true,
                iscsi_uri: handle.iscsi_uri,
                iqn: handle.iqn,
                device_path: handle.device_path,
                error_message: String::new(),
            })),
            Err(e) => Ok(Response::new(ProvisionVolumeResponse {
                success: false,
                error_message: e.to_string(),
                ..Default::default()
            })),
        }
    }

    async fn deprovision_volume(
        &self,
        request: Request<DeprovisionVolumeRequest>,
    ) -> Result<Response<DeprovisionVolumeResponse>, Status> {
        let req = request.into_inner();
        self.token_manager
            .validate_token(&req.token, &self.node_id)
            .map_err(Status::unauthenticated)?;

        match self.storage.deprovision_volume(&req.name).await {
            Ok(()) => Ok(Response::new(DeprovisionVolumeResponse {
                success: true,
                error_message: String::new(),
            })),
            Err(e) => Ok(Response::new(DeprovisionVolumeResponse {
                success: false,
                error_message: e.to_string(),
            })),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::storage::iscsi_target::MockIscsiTargetManager;
    use crate::storage::node::StorageNodeConfig;
    use crate::storage::zfs::MockZvolManager;

    fn make_service() -> (AetherStorageImpl, String) {
        let node_id = "storage-01".to_string();
        let token_manager = Arc::new(TokenManager::new(
            b"test-secret-key-test-secret-key".to_vec(),
        ));
        let token = token_manager.generate_token(&node_id).unwrap();

        let zvols = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
        let targets = Arc::new(MockIscsiTargetManager::new());
        let storage = Arc::new(StorageNode::new(
            zvols,
            targets,
            StorageNodeConfig::new("10.0.11.9:3260", "iqn.2025-01.io.microscaler"),
        ));
        (
            AetherStorageImpl::new(node_id, token_manager, storage),
            token,
        )
    }

    #[tokio::test]
    async fn provision_returns_iscsi_uri() {
        let (svc, token) = make_service();
        let resp = svc
            .provision_volume(Request::new(ProvisionVolumeRequest {
                token,
                name: "vm-abc".to_string(),
                size_bytes: 8192,
            }))
            .await
            .unwrap()
            .into_inner();

        assert!(
            resp.success,
            "provision should succeed: {}",
            resp.error_message
        );
        assert_eq!(
            resp.iscsi_uri,
            "iscsi://10.0.11.9:3260/iqn.2025-01.io.microscaler:vm-abc"
        );
        assert_eq!(resp.iqn, "iqn.2025-01.io.microscaler:vm-abc");
    }

    #[tokio::test]
    async fn provision_rejects_bad_token() {
        let (svc, _token) = make_service();
        let status = svc
            .provision_volume(Request::new(ProvisionVolumeRequest {
                token: "not-a-valid-token".to_string(),
                name: "vm-abc".to_string(),
                size_bytes: 8192,
            }))
            .await
            .expect_err("bad token must be rejected");
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn provision_then_deprovision() {
        let (svc, token) = make_service();
        svc.provision_volume(Request::new(ProvisionVolumeRequest {
            token: token.clone(),
            name: "vm-abc".to_string(),
            size_bytes: 8192,
        }))
        .await
        .unwrap();

        let deprovision_token = svc.token_manager.generate_token(&svc.node_id).unwrap();
        let resp = svc
            .deprovision_volume(Request::new(DeprovisionVolumeRequest {
                token: deprovision_token,
                name: "vm-abc".to_string(),
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(
            resp.success,
            "deprovision should succeed: {}",
            resp.error_message
        );
    }
}
