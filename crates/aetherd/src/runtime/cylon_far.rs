//! `cylon-far` adapter backed by the node-local Cylon FAR service.
//!
//! Deployments must expose this endpoint only to aetherd. The Resurrection Hub
//! calls Aether's northbound API; it must not call the same Cylon service in
//! parallel, which would create two physical lifecycle authorities.

use super::{RuntimeAdapter, RuntimeError, RuntimeObservation, RuntimeWorkload};
use aether_auth::cylon_proto::cylon_service_client::CylonServiceClient;
use aether_auth::cylon_proto::{
    CreateCylonVmRequest, CylonVmSpec, DeleteCylonVmRequest, EgressProxyConfig, GetCylonVmRequest,
    Volume, VolumeSource, WorkspaceConfig,
};
use async_trait::async_trait;
use serde::Deserialize;
use std::time::Duration;
use tonic::transport::{Certificate, Channel, ClientTlsConfig, Endpoint, Identity};
use tonic::Code;
use url::Url;

const MEBIBYTE: i64 = 1024 * 1024;

/// Non-secret runtime configuration emitted by Cylon's Resurrection Hub.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct CylonFarConfig {
    workspace_project: Option<String>,
    workspace_git_url: Option<String>,
    workspace_branch: Option<String>,
    llm_router_url: Option<String>,
    egress_billing_account_id: Option<String>,
}

/// Client adapter for the node-local Cylon FAR runtime service.
pub struct CylonFarAdapter {
    endpoint: String,
    tls_config: Option<ClientTlsConfig>,
}

impl CylonFarAdapter {
    /// Create an adapter for an explicit endpoint.
    #[must_use]
    pub fn new(endpoint: impl Into<String>, tls_config: Option<ClientTlsConfig>) -> Self {
        Self {
            endpoint: endpoint.into(),
            tls_config,
        }
    }

    /// Build from the dedicated `AETHER_CYLON_FAR_*` environment settings.
    pub fn from_env() -> Result<Self, RuntimeError> {
        let endpoint = required_env("AETHER_CYLON_FAR_ENDPOINT")?;
        let tls_config = tls_from_env(&endpoint)?;
        Ok(Self::new(endpoint, tls_config))
    }

    async fn client(&self) -> Result<CylonServiceClient<Channel>, RuntimeError> {
        let mut endpoint = Endpoint::from_shared(self.endpoint.clone())
            .map_err(|error| RuntimeError::InvalidConfig(error.to_string()))?
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(60));
        if self.endpoint.starts_with("https://") {
            let tls = self.tls_config.clone().ok_or_else(|| {
                RuntimeError::InvalidConfig(
                    "HTTPS cylon-far endpoint requires dedicated mTLS credentials".to_string(),
                )
            })?;
            endpoint = endpoint
                .tls_config(tls)
                .map_err(|error| RuntimeError::InvalidConfig(error.to_string()))?;
        }
        let channel = endpoint
            .connect()
            .await
            .map_err(|error| RuntimeError::Unavailable(error.to_string()))?;
        Ok(CylonServiceClient::new(channel))
    }
}

#[async_trait]
impl RuntimeAdapter for CylonFarAdapter {
    async fn ensure(&self, workload: &RuntimeWorkload) -> Result<RuntimeObservation, RuntimeError> {
        match self.get(&workload.workload_uuid).await {
            Ok(observation) => return Ok(observation),
            Err(RuntimeError::NotFound) => {}
            Err(error) => return Err(error),
        }

        let config = parse_config(&workload.config_json)?;
        let vm = build_vm_spec(workload, &config)?;
        let response = self
            .client()
            .await?
            .create_cylon_vm(tonic::Request::new(CreateCylonVmRequest { vm: Some(vm) }))
            .await
            .map_err(map_status)?
            .into_inner();
        observation(response.vm.as_ref())
    }

    async fn get(&self, workload_uuid: &str) -> Result<RuntimeObservation, RuntimeError> {
        let response = self
            .client()
            .await?
            .get_cylon_vm(tonic::Request::new(GetCylonVmRequest {
                id: workload_uuid.to_string(),
            }))
            .await
            .map_err(map_status)?
            .into_inner();
        observation(response.vm.as_ref())
    }

    async fn delete(&self, workload_uuid: &str) -> Result<bool, RuntimeError> {
        let result = self
            .client()
            .await?
            .delete_cylon_vm(tonic::Request::new(DeleteCylonVmRequest {
                id: workload_uuid.to_string(),
            }))
            .await;
        match result {
            Ok(_) => Ok(true),
            Err(status) if status.code() == Code::NotFound => Ok(false),
            Err(status) => Err(map_status(status)),
        }
    }
}

fn parse_config(raw: &[u8]) -> Result<CylonFarConfig, RuntimeError> {
    if raw.is_empty() {
        return Ok(CylonFarConfig::default());
    }
    serde_json::from_slice(raw).map_err(|error| RuntimeError::InvalidConfig(error.to_string()))
}

fn build_vm_spec(
    workload: &RuntimeWorkload,
    config: &CylonFarConfig,
) -> Result<CylonVmSpec, RuntimeError> {
    if workload.cpu_limit <= 0 || u8::try_from(workload.cpu_limit).is_err() {
        return Err(RuntimeError::InvalidConfig(
            "cpu_limit must be between 1 and 255".to_string(),
        ));
    }
    let memory_in_mb = memory_mebibytes(workload.memory_limit_bytes)?;
    let workspace_config = workspace_config(config)?;
    if let Some(url) = &config.llm_router_url {
        reject_embedded_credentials("LLM router URL", url)?;
    }
    Ok(CylonVmSpec {
        id: workload.workload_uuid.clone(),
        vcpu: workload.cpu_limit,
        memory_in_mb,
        root_volume: Some(Volume {
            id: "rootfs".to_string(),
            is_read_only: false,
            source: Some(VolumeSource {
                container_source: Some(workload.image_uri.clone()),
            }),
        }),
        cryosleep_config: None,
        vsock_tunnel_config: None,
        llm_router_injection: config.llm_router_url.clone(),
        egress_proxy_config: config
            .egress_billing_account_id
            .as_ref()
            .map(|billing_account_id| EgressProxyConfig {
                enabled: true,
                vsock_proxy_port: 8080,
                billing_account_id: billing_account_id.clone(),
            }),
        workspace_config,
    })
}

fn memory_mebibytes(bytes: i64) -> Result<i32, RuntimeError> {
    if bytes <= 0 {
        return Err(RuntimeError::InvalidConfig(
            "memory_limit_bytes must be positive".to_string(),
        ));
    }
    let rounded = bytes
        .checked_add(MEBIBYTE - 1)
        .ok_or_else(|| RuntimeError::InvalidConfig("memory limit overflow".to_string()))?
        / MEBIBYTE;
    i32::try_from(rounded)
        .map_err(|_| RuntimeError::InvalidConfig("memory limit exceeds Cylon API".to_string()))
}

fn workspace_config(config: &CylonFarConfig) -> Result<Option<WorkspaceConfig>, RuntimeError> {
    match (
        &config.workspace_project,
        &config.workspace_git_url,
        &config.workspace_branch,
    ) {
        (None, None, None) => Ok(None),
        (Some(project), Some(git_url), Some(branch)) => {
            reject_embedded_credentials("workspace URL", git_url)?;
            Ok(Some(WorkspaceConfig {
                project: project.clone(),
                git_url: git_url.clone(),
                branch: branch.clone(),
                github_token: String::new(),
            }))
        }
        _ => Err(RuntimeError::InvalidConfig(
            "workspace project, git URL, and branch must be supplied together".to_string(),
        )),
    }
}

fn reject_embedded_credentials(label: &str, raw: &str) -> Result<(), RuntimeError> {
    let url = Url::parse(raw)
        .map_err(|error| RuntimeError::InvalidConfig(format!("invalid {label}: {error}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(RuntimeError::InvalidConfig(format!(
            "{label} must not contain credentials"
        )));
    }
    Ok(())
}

fn observation(
    vm: Option<&aether_auth::cylon_proto::CylonVm>,
) -> Result<RuntimeObservation, RuntimeError> {
    let vm = vm.ok_or_else(|| RuntimeError::Failed("Cylon response omitted VM".to_string()))?;
    let status = vm
        .status
        .as_ref()
        .ok_or_else(|| RuntimeError::Failed("Cylon response omitted VM status".to_string()))?;
    let state = aether_auth::cylon_proto::cylon_vm_status::MacroState::try_from(status.state)
        .map(|state| state.as_str_name().to_string())
        .unwrap_or_else(|_| "PENDING".to_string());
    Ok(RuntimeObservation {
        state,
        message: status.message.clone(),
        ip_address: String::new(),
        mac_address: String::new(),
    })
}

fn map_status(status: tonic::Status) -> RuntimeError {
    match status.code() {
        Code::NotFound => RuntimeError::NotFound,
        Code::InvalidArgument => RuntimeError::InvalidConfig(status.message().to_string()),
        Code::Unavailable | Code::DeadlineExceeded => {
            RuntimeError::Unavailable(status.message().to_string())
        }
        _ => RuntimeError::Failed(status.to_string()),
    }
}

fn required_env(name: &str) -> Result<String, RuntimeError> {
    std::env::var(name)
        .ok()
        .filter(|value| !value.is_empty())
        .ok_or_else(|| RuntimeError::InvalidConfig(format!("{name} is required")))
}

fn tls_from_env(endpoint: &str) -> Result<Option<ClientTlsConfig>, RuntimeError> {
    if !endpoint.starts_with("https://") {
        return Ok(None);
    }
    let ca = read_pem("AETHER_CYLON_FAR_CA_CERT_PATH")?;
    let cert = read_pem("AETHER_CYLON_FAR_CLIENT_CERT_PATH")?;
    let key = read_pem("AETHER_CYLON_FAR_CLIENT_KEY_PATH")?;
    let server_name = std::env::var("AETHER_CYLON_FAR_TLS_SERVER_NAME")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "cylon-node".to_string());
    Ok(Some(
        ClientTlsConfig::new()
            .domain_name(server_name)
            .ca_certificate(Certificate::from_pem(ca))
            .identity(Identity::from_pem(cert, key)),
    ))
}

fn read_pem(name: &str) -> Result<Vec<u8>, RuntimeError> {
    let path = required_env(name)?;
    std::fs::read(&path).map_err(|error| {
        RuntimeError::InvalidConfig(format!("failed to read {name} at {path}: {error}"))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use aether_auth::cylon_proto::cylon_service_server::{CylonService, CylonServiceServer};
    use aether_auth::cylon_proto::{
        CreateCylonVmResponse, CylonVm, CylonVmStatus, ExecuteToolRequest, ExecuteToolResponse,
        GetCylonVmResponse, HibernateRequest, ListToolsRequest, ListToolsResponse,
        MigrateCylonVmRequest, MigrationChunk, ResurrectRequest,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tokio_stream::wrappers::TcpListenerStream;
    use tonic::{Request, Response, Status};

    #[derive(Clone, Default)]
    struct MockCylonService {
        vm: Arc<Mutex<Option<CylonVm>>>,
        creates: Arc<AtomicUsize>,
        deletes: Arc<AtomicUsize>,
    }

    #[tonic::async_trait]
    impl CylonService for MockCylonService {
        async fn create_cylon_vm(
            &self,
            request: Request<CreateCylonVmRequest>,
        ) -> Result<Response<CreateCylonVmResponse>, Status> {
            let spec = request
                .into_inner()
                .vm
                .ok_or_else(|| Status::invalid_argument("missing VM spec"))?;
            self.creates.fetch_add(1, Ordering::SeqCst);
            let vm = CylonVm {
                version: 1,
                spec: Some(spec),
                status: Some(CylonVmStatus {
                    state: aether_auth::cylon_proto::cylon_vm_status::MacroState::Running as i32,
                    message: "running".to_string(),
                    updated_at: None,
                }),
            };
            *self.vm.lock().await = Some(vm.clone());
            Ok(Response::new(CreateCylonVmResponse { vm: Some(vm) }))
        }

        async fn get_cylon_vm(
            &self,
            _request: Request<GetCylonVmRequest>,
        ) -> Result<Response<GetCylonVmResponse>, Status> {
            let vm = self
                .vm
                .lock()
                .await
                .clone()
                .ok_or_else(|| Status::not_found("VM not found"))?;
            Ok(Response::new(GetCylonVmResponse { vm: Some(vm) }))
        }

        async fn delete_cylon_vm(
            &self,
            _request: Request<DeleteCylonVmRequest>,
        ) -> Result<Response<()>, Status> {
            if self.vm.lock().await.take().is_none() {
                return Err(Status::not_found("VM not found"));
            }
            self.deletes.fetch_add(1, Ordering::SeqCst);
            Ok(Response::new(()))
        }

        async fn hibernate_cylon_vm(
            &self,
            _request: Request<HibernateRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused by adapter"))
        }

        async fn resurrect_cylon_vm(
            &self,
            _request: Request<ResurrectRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused by adapter"))
        }

        async fn migrate_cylon_vm(
            &self,
            _request: Request<MigrateCylonVmRequest>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused by adapter"))
        }

        async fn receive_migration(
            &self,
            _request: Request<tonic::Streaming<MigrationChunk>>,
        ) -> Result<Response<()>, Status> {
            Err(Status::unimplemented("unused by adapter"))
        }

        async fn execute_tool(
            &self,
            _request: Request<ExecuteToolRequest>,
        ) -> Result<Response<ExecuteToolResponse>, Status> {
            Err(Status::unimplemented("unused by adapter"))
        }

        async fn list_tools(
            &self,
            _request: Request<ListToolsRequest>,
        ) -> Result<Response<ListToolsResponse>, Status> {
            Err(Status::unimplemented("unused by adapter"))
        }
    }

    async fn spawn_mock_cylon(service: MockCylonService) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(CylonServiceServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        (format!("http://{address}"), handle)
    }

    fn workload(config_json: &[u8]) -> RuntimeWorkload {
        RuntimeWorkload {
            workload_uuid: "swarm-01".to_string(),
            name: "swarm-01".to_string(),
            cpu_limit: 2,
            memory_limit_bytes: 1536 * MEBIBYTE,
            image_uri: "ghcr.io/microscaler/cylon-rootfs-ubuntu:latest".to_string(),
            config_json: config_json.to_vec(),
        }
    }

    #[test]
    fn maps_non_secret_runtime_config_to_cylon() {
        let config = br#"{
            "workspace_project":"cylon",
            "workspace_git_url":"https://github.com/microscaler/cylon.git",
            "workspace_branch":"main",
            "llm_router_url":"http://router:4000",
            "egress_billing_account_id":"swarm-01"
        }"#;
        let parsed = parse_config(config).unwrap();
        let vm = build_vm_spec(&workload(config), &parsed).unwrap();
        assert_eq!(vm.id, "swarm-01");
        assert_eq!(vm.memory_in_mb, 1536);
        let workspace = vm.workspace_config.unwrap();
        assert_eq!(workspace.project, "cylon");
        assert!(workspace.github_token.is_empty());
    }

    #[test]
    fn rejects_secret_fields_and_credentials_in_urls() {
        let secret = br#"{"workspace_github_token":"secret"}"#;
        assert!(parse_config(secret).is_err());

        let embedded = CylonFarConfig {
            workspace_project: Some("cylon".to_string()),
            workspace_git_url: Some("https://token@github.com/microscaler/cylon.git".to_string()),
            workspace_branch: Some("main".to_string()),
            ..CylonFarConfig::default()
        };
        assert!(workspace_config(&embedded).is_err());

        let llm_secret = CylonFarConfig {
            llm_router_url: Some("https://token@llm.example.test/v1".to_string()),
            ..CylonFarConfig::default()
        };
        assert!(build_vm_spec(&workload(&[]), &llm_secret).is_err());
    }

    #[test]
    fn rounds_memory_up_without_overflow() {
        assert_eq!(memory_mebibytes(MEBIBYTE + 1).unwrap(), 2);
        assert!(memory_mebibytes(0).is_err());
        assert!(memory_mebibytes(i64::MAX).is_err());
    }

    #[tokio::test]
    async fn grpc_adapter_ensure_get_delete_is_idempotent() {
        let service = MockCylonService::default();
        let (endpoint, server) = spawn_mock_cylon(service.clone()).await;
        let adapter = CylonFarAdapter::new(endpoint, None);
        let config = br#"{
            "workspace_project":"cylon",
            "workspace_git_url":"https://github.com/microscaler/cylon.git",
            "workspace_branch":"main"
        }"#;

        let first = adapter.ensure(&workload(config)).await.unwrap();
        let second = adapter.ensure(&workload(config)).await.unwrap();
        let observed = adapter.get("swarm-01").await.unwrap();

        assert_eq!(first.state, "RUNNING");
        assert_eq!(second.state, "RUNNING");
        assert_eq!(observed.state, "RUNNING");
        assert_eq!(service.creates.load(Ordering::SeqCst), 1);
        assert!(adapter.delete("swarm-01").await.unwrap());
        assert!(!adapter.delete("swarm-01").await.unwrap());
        assert_eq!(service.deletes.load(Ordering::SeqCst), 1);
        server.abort();
    }
}
