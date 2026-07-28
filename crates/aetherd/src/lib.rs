// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]
#![allow(missing_docs)]

pub mod bidder;
pub mod cloud_init;
pub mod heartbeat;
pub mod hypervisor;
pub mod image;
pub mod migration;
pub mod network;
pub mod runtime;
pub mod storage;
pub mod storage_service;
pub mod telemetry;
pub mod vsock;

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::{Request, Response, Status};

use aether_auth::proto::aether_node_server::AetherNode;
use aether_auth::proto::{
    BidRequest, BidResponse, ExecuteVmRequest, ExecuteVmResponse, ListVMsRequest, ListVMsResponse,
    TeardownVmRequest, TeardownVmResponse, VmDetails,
};
use aether_auth::token::TokenManager;

use crate::bidder::Bidder;
use crate::hypervisor::qemu::{QemuConfig, QemuDiskFormat, QemuHypervisor};
use crate::hypervisor::Hypervisor;
use crate::image::{is_native_kvm_runtime, KvmImageManager, KvmImageResolver, PreparedKvmImage};
use crate::runtime::{RuntimeError, RuntimeRegistry, RuntimeWorkload};
use crate::telemetry::TelemetryCollector;

/// Struct tracking details of an actively running VM.
pub struct ActiveVm {
    /// Metadata about the VM.
    pub details: VmDetails,
    /// The hypervisor instance managing the process.
    pub hypervisor: Box<dyn Hypervisor>,
    /// Optional iSCSI IQN if this VM uses a network volume.
    pub iscsi_iqn: Option<String>,
    /// Per-workload disk owned by Aether, if one was created.
    pub owned_disk_path: Option<std::path::PathBuf>,
    /// Cloud-Init ISO handle kept in memory to maintain tempfile scope.
    pub _iso: crate::cloud_init::CloudInitIso,
}

/// Workload owned by a subordinate runtime-class adapter.
#[derive(Clone)]
pub struct AdapterVm {
    /// Last runtime observation.
    pub details: VmDetails,
    /// Exact runtime class used for subsequent get/delete operations.
    pub runtime_class: String,
}

/// gRPC service implementation for Aether Node Daemon.
pub struct AetherNodeImpl {
    /// Unique identifier for the node.
    pub node_id: String,
    /// Allocated pool: "COMPUTE" or "INFRA".
    pub pool: String,
    /// Authenticator for token verification.
    pub token_manager: Arc<TokenManager>,
    /// Telemetry collector to fetch host metrics.
    pub telemetry_collector: Arc<TelemetryCollector>,
    /// Bidder calculator to compute auction scores.
    pub bidder: Arc<Bidder>,
    /// Map of active VMs currently running on this node daemon.
    pub active_vms: Arc<Mutex<HashMap<String, ActiveVm>>>,
    /// Workloads delegated to runtime-class adapters.
    pub adapter_vms: Arc<Mutex<HashMap<String, AdapterVm>>>,
    /// Available node-local runtime adapters.
    pub runtime_registry: Arc<RuntimeRegistry>,
    /// Native KVM image materializer.
    pub kvm_images: Arc<dyn KvmImageResolver>,
    /// QEMU executable used by the native runtime.
    qemu_bin: std::path::PathBuf,
    /// Whether this host passed the native KVM capability preflight.
    native_kvm_available: bool,
    /// Serializes ensure/delete transitions on this node for idempotency.
    lifecycle_lock: Arc<Mutex<()>>,
    /// Manager for VM migrations.
    pub migration_manager: Arc<dyn crate::migration::MigrationManager>,
    /// Manager for iSCSI sessions.
    pub iscsi_manager: Arc<dyn crate::storage::iscsi::IscsiManager>,
}

impl AetherNodeImpl {
    /// Creates a new instance of AetherNodeImpl.
    pub fn new(
        node_id: String,
        pool: String,
        token_manager: Arc<TokenManager>,
        telemetry_collector: Arc<TelemetryCollector>,
        bidder: Arc<Bidder>,
        migration_manager: Arc<dyn crate::migration::MigrationManager>,
        iscsi_manager: Arc<dyn crate::storage::iscsi::IscsiManager>,
    ) -> Self {
        let qemu_bin = std::env::var_os("AETHER_QEMU_BIN")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/usr/bin/qemu-system-x86_64"));
        let qemu_img_bin = std::env::var_os("AETHER_QEMU_IMG_BIN")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/usr/bin/qemu-img"));
        let native_kvm_available =
            native_kvm_preflight(Path::new("/dev/kvm"), &qemu_bin, &qemu_img_bin);
        Self {
            node_id,
            pool,
            token_manager,
            telemetry_collector,
            bidder,
            active_vms: Arc::new(Mutex::new(HashMap::new())),
            adapter_vms: Arc::new(Mutex::new(HashMap::new())),
            runtime_registry: Arc::new(RuntimeRegistry::new()),
            kvm_images: Arc::new(KvmImageManager::from_environment()),
            qemu_bin,
            native_kvm_available,
            lifecycle_lock: Arc::new(Mutex::new(())),
            migration_manager,
            iscsi_manager,
        }
    }

    /// Attach the immutable runtime registry used by `ExecuteVM`.
    #[must_use]
    pub fn with_runtime_registry(mut self, runtime_registry: Arc<RuntimeRegistry>) -> Self {
        self.runtime_registry = runtime_registry;
        self
    }

    /// Attach the native KVM image resolver used by `ExecuteVM`.
    #[must_use]
    pub fn with_kvm_image_resolver(mut self, resolver: Arc<dyn KvmImageResolver>) -> Self {
        self.kvm_images = resolver;
        self
    }

    /// Override native KVM capability and QEMU binary for hermetic tests.
    #[must_use]
    pub fn with_test_kvm_runtime(mut self, qemu_bin: impl Into<std::path::PathBuf>) -> Self {
        self.qemu_bin = qemu_bin.into();
        self.native_kvm_available = true;
        self
    }

    async fn execute_with_adapter(
        &self,
        req: &ExecuteVmRequest,
    ) -> Result<Response<ExecuteVmResponse>, Status> {
        if let Some(existing) = self
            .adapter_vms
            .lock()
            .await
            .get(&req.workload_uuid)
            .cloned()
        {
            return Ok(runtime_response(&existing.details));
        }
        let adapter = self
            .runtime_registry
            .get(&req.runtime_class)
            .ok_or_else(|| Status::failed_precondition("runtime class is not configured"))?;
        let observation = adapter
            .ensure(&RuntimeWorkload {
                workload_uuid: req.workload_uuid.clone(),
                name: req.name.clone(),
                cpu_limit: req.cpu_limit,
                memory_limit_bytes: req.memory_limit_bytes,
                image_uri: req.image_uri.clone(),
                config_json: req.runtime_config_json.clone(),
            })
            .await
            .map_err(runtime_status)?;
        let details = VmDetails {
            uuid: req.workload_uuid.clone(),
            name: req.name.clone(),
            state: observation.state,
            ip_address: observation.ip_address,
            mac_address: observation.mac_address,
        };
        self.adapter_vms.lock().await.insert(
            req.workload_uuid.clone(),
            AdapterVm {
                details: details.clone(),
                runtime_class: req.runtime_class.clone(),
            },
        );
        Ok(runtime_response(&details))
    }

    async fn teardown_adapter(
        &self,
        workload_uuid: &str,
        requested_runtime_class: &str,
    ) -> Result<Option<bool>, Status> {
        let existing = self.adapter_vms.lock().await.get(workload_uuid).cloned();
        let runtime_class = match existing.as_ref() {
            Some(existing) => existing.runtime_class.as_str(),
            None if is_native_kvm_runtime(requested_runtime_class) => return Ok(None),
            None => requested_runtime_class,
        };
        let adapter = self
            .runtime_registry
            .get(runtime_class)
            .ok_or_else(|| Status::failed_precondition("runtime class is not configured"))?;
        let deleted = adapter
            .delete(workload_uuid)
            .await
            .map_err(runtime_status)?;
        // A positive deletion and an authoritative missing response both clear
        // any stale node-local registration.
        self.adapter_vms.lock().await.remove(workload_uuid);
        Ok(Some(deleted))
    }

    async fn execute_native_kvm(
        &self,
        req: &ExecuteVmRequest,
    ) -> Result<Response<ExecuteVmResponse>, Status> {
        if !self.native_kvm_available {
            return Err(Status::failed_precondition(
                "native KVM requires usable /dev/kvm and executable qemu-system-x86_64/qemu-img",
            ));
        }
        crate::image::validate_workload_id(&req.workload_uuid)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let vcpu_count = u32::try_from(req.cpu_limit)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| Status::invalid_argument("cpu_limit must be positive"))?;
        let mem_size_mib = req
            .memory_limit_bytes
            .checked_add(1024 * 1024 - 1)
            .filter(|value| *value > 0)
            .and_then(|value| u32::try_from(value / (1024 * 1024)).ok())
            .ok_or_else(|| Status::invalid_argument("memory limit is invalid or too large"))?;

        let ci_config = crate::cloud_init::CloudInitConfig {
            instance_id: req.workload_uuid.clone(),
            hostname: req.name.clone(),
            user_data: "#cloud-config\n".to_string(),
        };
        let iso = crate::cloud_init::CloudInitIsoBuilder::new(ci_config)
            .build_iso()
            .await
            .map_err(Status::internal)?;
        let iso_path = iso.path().to_string_lossy().into_owned();
        let (image, iscsi_iqn) = self.prepare_native_disk(req).await?;
        let uuid = req.workload_uuid.clone();
        let qemu_config = QemuConfig {
            vcpu_count,
            mem_size_mib,
            disk_image_path: image.disk_path.to_string_lossy().into_owned(),
            disk_format: image.disk_format,
            qmp_socket_path: std::env::temp_dir()
                .join(format!("qmp-{uuid}.sock"))
                .to_string_lossy()
                .into_owned(),
            host_tap_device: None,
            cloud_init_iso: Some(iso_path),
            kernel_image_path: image
                .kernel_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            initrd_image_path: image
                .initrd_path
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            kernel_args: image.kernel_args.clone(),
        };
        let log_path = std::env::temp_dir()
            .join(format!("qemu-{uuid}.log"))
            .to_string_lossy()
            .into_owned();
        let qemu_bin = self.qemu_bin.to_string_lossy().into_owned();
        let mut qemu = QemuHypervisor::new(uuid.clone(), qemu_bin.clone(), log_path, qemu_config);
        if self
            .qemu_bin
            .file_name()
            .is_some_and(|name| name == "sleep")
        {
            qemu.extra_args = vec!["1000".to_string()];
        }
        let hypervisor: Box<dyn Hypervisor> = Box::new(qemu);

        if let Err(error) = hypervisor.spawn().await {
            self.rollback_prepared_disk(&image, iscsi_iqn.as_deref())
                .await;
            return Err(Status::internal(format!("QEMU/KVM spawn failed: {error}")));
        }
        if let Some(qmp_path) = hypervisor.get_qmp_socket_path() {
            let _ = self.migration_manager.register_vm(&uuid, &qmp_path).await;
        }

        let details = VmDetails {
            uuid: uuid.clone(),
            name: req.name.clone(),
            state: "RUNNING".to_string(),
            ip_address: "192.168.1.100".to_string(),
            mac_address: if req.mac_address.is_empty() {
                "52:54:00:12:34:56".to_string()
            } else {
                req.mac_address.clone()
            },
        };
        self.active_vms.lock().await.insert(
            uuid,
            ActiveVm {
                details: details.clone(),
                hypervisor,
                iscsi_iqn,
                owned_disk_path: image.owned_disk_path,
                _iso: iso,
            },
        );
        Ok(runtime_response(&details))
    }

    async fn prepare_native_disk(
        &self,
        req: &ExecuteVmRequest,
    ) -> Result<(PreparedKvmImage, Option<String>), Status> {
        let Some(stripped) = req.image_uri.strip_prefix("iscsi://") else {
            let image = self
                .kvm_images
                .prepare(&req.image_uri, &req.workload_uuid)
                .await
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
            return Ok((image, None));
        };
        let (portal_ip, iqn) = stripped
            .split_once('/')
            .ok_or_else(|| Status::invalid_argument("iSCSI image URI must contain portal/IQN"))?;
        if portal_ip.is_empty() || iqn.is_empty() {
            return Err(Status::invalid_argument(
                "iSCSI image URI must contain non-empty portal and IQN",
            ));
        }
        let disk = self
            .iscsi_manager
            .login_target(portal_ip, iqn)
            .await
            .map_err(|error| Status::internal(format!("iSCSI login failed: {error}")))?;
        Ok((
            PreparedKvmImage {
                disk_path: disk.into(),
                disk_format: QemuDiskFormat::Raw,
                kernel_path: None,
                initrd_path: None,
                kernel_args: None,
                owned_disk_path: None,
            },
            Some(iqn.to_string()),
        ))
    }

    async fn rollback_prepared_disk(&self, image: &PreparedKvmImage, iscsi_iqn: Option<&str>) {
        if let Some(path) = image.owned_disk_path.as_deref() {
            let _ = self.kvm_images.cleanup(path).await;
        }
        if let Some(iqn) = iscsi_iqn {
            let _ = self.iscsi_manager.logout_target(iqn).await;
        }
    }
}

fn runtime_response(details: &VmDetails) -> Response<ExecuteVmResponse> {
    Response::new(ExecuteVmResponse {
        success: true,
        ip_address: details.ip_address.clone(),
        mac_address: details.mac_address.clone(),
        error_message: String::new(),
    })
}

fn runtime_status(error: RuntimeError) -> Status {
    match error {
        RuntimeError::NotFound => Status::not_found(error.to_string()),
        RuntimeError::InvalidConfig(_) => Status::invalid_argument(error.to_string()),
        RuntimeError::Unavailable(_) => Status::unavailable(error.to_string()),
        RuntimeError::Failed(_) => Status::internal(error.to_string()),
    }
}

fn native_kvm_preflight(kvm_device: &Path, qemu_bin: &Path, qemu_img_bin: &Path) -> bool {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(kvm_device)
        .is_ok()
        && is_executable_file(qemu_bin)
        && is_executable_file(qemu_img_bin)
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[tonic::async_trait]
impl AetherNode for AetherNodeImpl {
    async fn request_reverse_bid(
        &self,
        request: Request<BidRequest>,
    ) -> Result<Response<BidResponse>, Status> {
        let req = request.into_inner();
        if is_native_kvm_runtime(&req.runtime_class) && !self.native_kvm_available {
            return Ok(Response::new(BidResponse {
                node_id: self.node_id.clone(),
                score: -1,
            }));
        }
        if !is_native_kvm_runtime(&req.runtime_class)
            && self.runtime_registry.get(&req.runtime_class).is_none()
        {
            return Ok(Response::new(BidResponse {
                node_id: self.node_id.clone(),
                score: -1,
            }));
        }
        let migration_count = self.migration_manager.get_active_migration_count().await;
        let metrics = self.telemetry_collector.collect(migration_count);
        let score = self.bidder.calculate_bid(
            &metrics,
            req.cpu_request,
            req.memory_request_bytes,
            req.disk_request_bytes,
        );

        Ok(Response::new(BidResponse {
            node_id: self.node_id.clone(),
            score,
        }))
    }

    async fn execute_vm(
        &self,
        request: Request<ExecuteVmRequest>,
    ) -> Result<Response<ExecuteVmResponse>, Status> {
        let req = request.into_inner();
        self.token_manager
            .validate_token(&req.token, &self.node_id)
            .map_err(Status::unauthenticated)?;

        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        if !is_native_kvm_runtime(&req.runtime_class) {
            return self.execute_with_adapter(&req).await;
        }

        if let Some(existing) = self.active_vms.lock().await.get(&req.workload_uuid) {
            return Ok(runtime_response(&existing.details));
        }

        self.execute_native_kvm(&req).await
    }

    async fn teardown_vm(
        &self,
        request: Request<TeardownVmRequest>,
    ) -> Result<Response<TeardownVmResponse>, Status> {
        let req = request.into_inner();
        self.token_manager
            .validate_token(&req.token, &self.node_id)
            .map_err(Status::unauthenticated)?;

        let _lifecycle_guard = self.lifecycle_lock.lock().await;
        if let Some(deleted) = self
            .teardown_adapter(&req.workload_uuid, &req.runtime_class)
            .await?
        {
            return if deleted {
                Ok(Response::new(TeardownVmResponse {
                    success: true,
                    error_message: String::new(),
                }))
            } else {
                Err(Status::not_found("VM not found"))
            };
        }

        let mut active = self.active_vms.lock().await;
        if let Some(vm) = active.remove(&req.workload_uuid) {
            vm.hypervisor
                .stop()
                .await
                .map_err(|e| Status::internal(format!("Hypervisor stop failed: {}", e)))?;

            // Unregister from migration manager
            let _ = self
                .migration_manager
                .unregister_vm(&req.workload_uuid)
                .await;

            // iSCSI logout if applicable
            if let Some(iqn) = vm.iscsi_iqn {
                let _ = self.iscsi_manager.logout_target(&iqn).await;
            }

            if let Some(path) = vm.owned_disk_path {
                self.kvm_images
                    .cleanup(&path)
                    .await
                    .map_err(|error| Status::internal(error.to_string()))?;
            }

            Ok(Response::new(TeardownVmResponse {
                success: true,
                error_message: String::new(),
            }))
        } else {
            Err(Status::not_found("VM not found"))
        }
    }

    async fn list_v_ms(
        &self,
        _request: Request<ListVMsRequest>,
    ) -> Result<Response<ListVMsResponse>, Status> {
        let mut active = self.active_vms.lock().await;
        let mut vms = Vec::new();
        for vm in active.values_mut() {
            if let Ok(status) = vm.hypervisor.query_status().await {
                vm.details.state = status;
            }
            vms.push(vm.details.clone());
        }
        drop(active);

        let adapters: Vec<AdapterVm> = self.adapter_vms.lock().await.values().cloned().collect();
        for adapter_vm in adapters {
            let details = match self.runtime_registry.get(&adapter_vm.runtime_class) {
                Some(adapter) => match adapter.get(&adapter_vm.details.uuid).await {
                    Ok(observation) => VmDetails {
                        uuid: adapter_vm.details.uuid.clone(),
                        name: adapter_vm.details.name.clone(),
                        state: observation.state,
                        ip_address: observation.ip_address,
                        mac_address: observation.mac_address,
                    },
                    Err(_) => adapter_vm.details,
                },
                None => adapter_vm.details,
            };
            self.adapter_vms.lock().await.insert(
                details.uuid.clone(),
                AdapterVm {
                    details: details.clone(),
                    runtime_class: adapter_vm.runtime_class,
                },
            );
            vms.push(details);
        }
        Ok(Response::new(ListVMsResponse { vms }))
    }

    async fn prepare_migration(
        &self,
        request: Request<aether_auth::proto::PrepareMigrationRequest>,
    ) -> Result<Response<aether_auth::proto::PrepareMigrationResponse>, Status> {
        let req = request.into_inner();
        self.token_manager
            .validate_token(&req.token, &self.node_id)
            .map_err(Status::unauthenticated)?;

        self.migration_manager
            .prepare_incoming(&req.workload_uuid, req.port as u16, req.use_tls)
            .await
            .map_err(Status::internal)?;

        Ok(Response::new(
            aether_auth::proto::PrepareMigrationResponse {
                success: true,
                error_message: String::new(),
            },
        ))
    }

    async fn start_migration(
        &self,
        request: Request<aether_auth::proto::StartMigrationRequest>,
    ) -> Result<Response<aether_auth::proto::StartMigrationResponse>, Status> {
        let req = request.into_inner();
        self.token_manager
            .validate_token(&req.token, &self.node_id)
            .map_err(Status::unauthenticated)?;

        let params = crate::migration::MigrationParams {
            destination_node: "unknown".to_string(), // Node ID not in proto yet
            destination_ip: req.destination_ip,
            port: req.port as u16,
            use_tls: req.use_tls,
            max_bandwidth: req.max_bandwidth,
        };

        self.migration_manager
            .start_migration(&req.workload_uuid, params)
            .await
            .map_err(Status::internal)?;

        Ok(Response::new(aether_auth::proto::StartMigrationResponse {
            success: true,
            error_message: String::new(),
        }))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod capability_tests {
    use super::*;

    #[test]
    fn native_kvm_preflight_requires_device_access_and_executable_tools() {
        let directory = tempfile::tempdir().unwrap();
        let kvm = directory.path().join("kvm");
        let qemu = directory.path().join("qemu-system-x86_64");
        let qemu_img = directory.path().join("qemu-img");
        for path in [&kvm, &qemu, &qemu_img] {
            std::fs::write(path, b"test").unwrap();
        }
        for path in [&qemu, &qemu_img] {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).unwrap();
        }

        assert!(native_kvm_preflight(&kvm, &qemu, &qemu_img));

        let mut permissions = std::fs::metadata(&qemu_img).unwrap().permissions();
        permissions.set_mode(0o644);
        std::fs::set_permissions(&qemu_img, permissions).unwrap();
        assert!(!native_kvm_preflight(&kvm, &qemu, &qemu_img));
    }
}
