// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use async_trait::async_trait;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tonic::Request;

use aether_auth::proto::aether_node_server::AetherNode;
use aether_auth::proto::{BidRequest, ExecuteVmRequest, ListVMsRequest, TeardownVmRequest};
use aether_auth::token::TokenManager;
use aetherd::bidder::Bidder;
use aetherd::migration::RealMigrationManager;
use aetherd::runtime::{
    RuntimeAdapter, RuntimeError, RuntimeObservation, RuntimeRegistry, RuntimeWorkload,
};
use aetherd::storage::iscsi::RealIscsiManager;
use aetherd::telemetry::TelemetryCollector;
use aetherd::AetherNodeImpl;

struct TestContext {
    _temp_dir: tempfile::TempDir,
}

type SetupResult =
    Result<(TestContext, Arc<TelemetryCollector>, Arc<Bidder>), Box<dyn std::error::Error>>;

fn setup_test_context() -> SetupResult {
    let dir = tempfile::tempdir()?;
    let loadavg_path = dir.path().join("loadavg");
    let meminfo_path = dir.path().join("meminfo");
    let nvme_temp_path = dir.path().join("nvme_temp");

    std::fs::write(&loadavg_path, "0.10 0.20 0.30 1/100 12345\n")?;
    std::fs::write(
        &meminfo_path,
        "MemTotal:        16384000 kB\nMemFree:          8192000 kB\nMemAvailable:     8192000 kB\n",
    )?;
    std::fs::write(&nvme_temp_path, "35000\n")?;

    let config = aetherd::telemetry::TelemetryConfig {
        loadavg_path: loadavg_path
            .to_str()
            .ok_or("Invalid loadavg path")?
            .to_string(),
        meminfo_path: meminfo_path
            .to_str()
            .ok_or("Invalid meminfo path")?
            .to_string(),
        nvme_temp_path: nvme_temp_path
            .to_str()
            .ok_or("Invalid nvme_temp path")?
            .to_string(),
        mount_point: "/".to_string(),
    };

    let telemetry_collector = Arc::new(TelemetryCollector::new(config));
    let bidder = Arc::new(Bidder::new(aetherd::bidder::BidderConfig::default()));

    Ok((TestContext { _temp_dir: dir }, telemetry_collector, bidder))
}

#[derive(Default)]
struct MockRuntimeAdapter {
    ensures: AtomicUsize,
    gets: AtomicUsize,
    deletes: AtomicUsize,
}

#[async_trait]
impl RuntimeAdapter for MockRuntimeAdapter {
    async fn ensure(
        &self,
        _workload: &RuntimeWorkload,
    ) -> Result<RuntimeObservation, RuntimeError> {
        self.ensures.fetch_add(1, Ordering::SeqCst);
        Ok(RuntimeObservation {
            state: "RUNNING".to_string(),
            message: "running".to_string(),
            ip_address: "10.20.0.10".to_string(),
            mac_address: "52:54:00:00:00:10".to_string(),
        })
    }

    async fn get(&self, _workload_uuid: &str) -> Result<RuntimeObservation, RuntimeError> {
        self.gets.fetch_add(1, Ordering::SeqCst);
        Ok(RuntimeObservation {
            state: "RUNNING".to_string(),
            ..RuntimeObservation::default()
        })
    }

    async fn delete(&self, _workload_uuid: &str) -> Result<bool, RuntimeError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

#[tokio::test]
async fn test_node_reverse_bid() -> Result<(), Box<dyn std::error::Error>> {
    let token_manager = Arc::new(TokenManager::new(
        b"supersecretkeyforauthsupersecretkeyforauth".to_vec(),
    ));
    let (_ctx, telemetry_collector, bidder) = setup_test_context()?;
    let migration_manager = Arc::new(RealMigrationManager::new("127.0.0.1".to_string()));
    let iscsi_manager = Arc::new(RealIscsiManager);

    let node = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager,
        telemetry_collector,
        bidder,
        migration_manager,
        iscsi_manager,
    )
    .with_test_kvm_runtime("sleep");

    let res = node
        .request_reverse_bid(Request::new(BidRequest {
            workload_uuid: "uuid-123".to_string(),
            cpu_request: 2,
            memory_request_bytes: 1024 * 1024 * 1024,
            disk_request_bytes: 2048,
            runtime_class: String::new(),
        }))
        .await?;

    let inner = res.into_inner();
    assert_eq!(inner.node_id, "test-node-1");
    assert!(inner.score > 0);
    assert!(inner.score <= 1000);

    let native = node
        .request_reverse_bid(Request::new(BidRequest {
            workload_uuid: "uuid-124".to_string(),
            cpu_request: 2,
            memory_request_bytes: 1024 * 1024 * 1024,
            disk_request_bytes: 2048,
            runtime_class: "aether-kvm".to_string(),
        }))
        .await?
        .into_inner();
    assert!(native.score > 0);
    Ok(())
}

#[tokio::test]
async fn reverse_bid_rejects_unconfigured_runtime_class() -> Result<(), Box<dyn std::error::Error>>
{
    let token_manager = Arc::new(TokenManager::new(
        b"supersecretkeyforauthsupersecretkeyforauth".to_vec(),
    ));
    let (_ctx, telemetry_collector, bidder) = setup_test_context()?;
    let node = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager,
        telemetry_collector,
        bidder,
        Arc::new(RealMigrationManager::new("127.0.0.1".to_string())),
        Arc::new(RealIscsiManager),
    );

    let rejected = node
        .request_reverse_bid(Request::new(BidRequest {
            workload_uuid: "swarm-1".to_string(),
            cpu_request: 2,
            memory_request_bytes: 1024 * 1024 * 1024,
            disk_request_bytes: 2048,
            runtime_class: "cylon-far".to_string(),
        }))
        .await?
        .into_inner();
    assert_eq!(rejected.score, -1);

    let native_rejected = node
        .request_reverse_bid(Request::new(BidRequest {
            workload_uuid: "native-1".to_string(),
            cpu_request: 2,
            memory_request_bytes: 1024 * 1024 * 1024,
            disk_request_bytes: 2048,
            runtime_class: "aether-kvm".to_string(),
        }))
        .await?
        .into_inner();
    assert_eq!(native_rejected.score, -1);

    let mut registry = RuntimeRegistry::new();
    registry.register("cylon-far", Arc::new(MockRuntimeAdapter::default()));
    let (_capable_ctx, capable_telemetry, capable_bidder) = setup_test_context()?;
    let capable = AetherNodeImpl::new(
        "test-node-2".to_string(),
        "COMPUTE".to_string(),
        Arc::new(TokenManager::new(
            b"anothersecretkeyforauthanothersecretkey".to_vec(),
        )),
        capable_telemetry,
        capable_bidder,
        Arc::new(RealMigrationManager::new("127.0.0.1".to_string())),
        Arc::new(RealIscsiManager),
    )
    .with_runtime_registry(Arc::new(registry));
    let accepted = capable
        .request_reverse_bid(Request::new(BidRequest {
            workload_uuid: "swarm-1".to_string(),
            cpu_request: 2,
            memory_request_bytes: 1024 * 1024 * 1024,
            disk_request_bytes: 2048,
            runtime_class: "cylon-far".to_string(),
        }))
        .await?
        .into_inner();
    assert!(accepted.score > 0);

    Ok(())
}

#[tokio::test]
async fn test_node_execute_vm_validation() -> Result<(), Box<dyn std::error::Error>> {
    let token_manager = Arc::new(TokenManager::new(
        b"supersecretkeyforauthsupersecretkeyforauth".to_vec(),
    ));
    let (_ctx, telemetry_collector, bidder) = setup_test_context()?;
    let migration_manager = Arc::new(RealMigrationManager::new("127.0.0.1".to_string()));
    let iscsi_manager = Arc::new(RealIscsiManager);

    let node = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager.clone(),
        telemetry_collector,
        bidder,
        migration_manager,
        iscsi_manager,
    )
    .with_test_kvm_runtime("sleep");

    // Generate valid token
    let token = token_manager.generate_token("test-node-1")?;

    // Valid execute_vm
    let res = node
        .execute_vm(Request::new(ExecuteVmRequest {
            token: token.clone(),
            workload_uuid: "uuid-123".to_string(),
            name: "test-vm".to_string(),
            cpu_limit: 2,
            memory_limit_bytes: 1024 * 1024 * 1024,
            image_uri: "docker://test".to_string(),
            mac_address: String::new(),
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
        }))
        .await?;

    assert!(res.into_inner().success);

    // Tampered token execute_vm
    let mut parts: Vec<&str> = token.split(':').collect();
    parts[3] = "invalid_signature";
    let bad_token = format!("{}:{}:{}:{}", parts[0], parts[1], parts[2], parts[3]);

    let res_err = node
        .execute_vm(Request::new(ExecuteVmRequest {
            token: bad_token,
            workload_uuid: "uuid-123".to_string(),
            name: "test-vm".to_string(),
            cpu_limit: 2,
            memory_limit_bytes: 1024 * 1024 * 1024,
            image_uri: "docker://test".to_string(),
            mac_address: String::new(),
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
        }))
        .await;

    let err = res_err.err().ok_or("Expected unauthenticated error")?;
    assert_eq!(err.code(), tonic::Code::Unauthenticated);

    // Clean up
    let teardown_token = token_manager.generate_token("test-node-1")?;
    let _ = node
        .teardown_vm(Request::new(TeardownVmRequest {
            token: teardown_token,
            workload_uuid: "uuid-123".to_string(),
            runtime_class: String::new(),
        }))
        .await;

    Ok(())
}

#[tokio::test]
async fn test_node_teardown_vm_validation() -> Result<(), Box<dyn std::error::Error>> {
    let token_manager = Arc::new(TokenManager::new(
        b"supersecretkeyforauthsupersecretkeyforauth".to_vec(),
    ));
    let (_ctx, telemetry_collector, bidder) = setup_test_context()?;
    let migration_manager = Arc::new(RealMigrationManager::new("127.0.0.1".to_string()));
    let iscsi_manager = Arc::new(RealIscsiManager);

    let node = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager.clone(),
        telemetry_collector,
        bidder,
        migration_manager,
        iscsi_manager,
    )
    .with_test_kvm_runtime("sleep");

    // Generate valid token
    let token = token_manager.generate_token("test-node-1")?;

    // Execute first
    let exec_res = node
        .execute_vm(Request::new(ExecuteVmRequest {
            token: token.clone(),
            workload_uuid: "uuid-123".to_string(),
            name: "test-vm".to_string(),
            cpu_limit: 2,
            memory_limit_bytes: 1024 * 1024 * 1024,
            image_uri: "docker://test".to_string(),
            mac_address: String::new(),
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
        }))
        .await?;
    assert!(exec_res.into_inner().success);

    // Valid teardown_vm
    let teardown_token = token_manager.generate_token("test-node-1")?;
    let res = node
        .teardown_vm(Request::new(TeardownVmRequest {
            token: teardown_token,
            workload_uuid: "uuid-123".to_string(),
            runtime_class: String::new(),
        }))
        .await?;

    assert!(res.into_inner().success);

    // Tampered token teardown_vm
    let mut parts: Vec<&str> = token.split(':').collect();
    parts[3] = "invalid_signature";
    let bad_token = format!("{}:{}:{}:{}", parts[0], parts[1], parts[2], parts[3]);

    let res_err = node
        .teardown_vm(Request::new(TeardownVmRequest {
            token: bad_token,
            workload_uuid: "uuid-123".to_string(),
            runtime_class: String::new(),
        }))
        .await;

    let err = res_err.err().ok_or("Expected unauthenticated error")?;
    assert_eq!(err.code(), tonic::Code::Unauthenticated);
    Ok(())
}

#[tokio::test]
async fn test_node_list_vms() -> Result<(), Box<dyn std::error::Error>> {
    let token_manager = Arc::new(TokenManager::new(
        b"supersecretkeyforauthsupersecretkeyforauth".to_vec(),
    ));
    let (_ctx, telemetry_collector, bidder) = setup_test_context()?;
    let migration_manager = Arc::new(RealMigrationManager::new("127.0.0.1".to_string()));
    let iscsi_manager = Arc::new(RealIscsiManager);

    let node = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager.clone(),
        telemetry_collector,
        bidder,
        migration_manager,
        iscsi_manager,
    )
    .with_test_kvm_runtime("sleep");

    let token = token_manager.generate_token("test-node-1")?;

    let res = node.list_v_ms(Request::new(ListVMsRequest {})).await?;
    assert!(res.into_inner().vms.is_empty());

    // Spawn VM
    let _ = node
        .execute_vm(Request::new(ExecuteVmRequest {
            token: token.clone(),
            workload_uuid: "uuid-123".to_string(),
            name: "test-vm".to_string(),
            cpu_limit: 2,
            memory_limit_bytes: 1024 * 1024 * 1024,
            image_uri: "docker://test".to_string(),
            mac_address: String::new(),
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
        }))
        .await?;

    let res2 = node.list_v_ms(Request::new(ListVMsRequest {})).await?;
    assert_eq!(res2.into_inner().vms.len(), 1);

    // Cleanup VM
    let teardown_token = token_manager.generate_token("test-node-1")?;
    let _ = node
        .teardown_vm(Request::new(TeardownVmRequest {
            token: teardown_token,
            workload_uuid: "uuid-123".to_string(),
            runtime_class: String::new(),
        }))
        .await;

    Ok(())
}

#[tokio::test]
async fn runtime_adapter_is_idempotent_and_restart_safe_for_delete(
) -> Result<(), Box<dyn std::error::Error>> {
    let token_manager = Arc::new(TokenManager::new(
        b"supersecretkeyforauthsupersecretkeyforauth".to_vec(),
    ));
    let (_first_context, first_telemetry, first_bidder) = setup_test_context()?;
    let adapter = Arc::new(MockRuntimeAdapter::default());
    let mut registry = RuntimeRegistry::new();
    registry.register("cylon-far", adapter.clone());
    let registry = Arc::new(registry);
    let node = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager.clone(),
        first_telemetry,
        first_bidder,
        Arc::new(RealMigrationManager::new("127.0.0.1".to_string())),
        Arc::new(RealIscsiManager),
    )
    .with_runtime_registry(Arc::clone(&registry));
    let token = token_manager.generate_token("test-node-1")?;
    let request = ExecuteVmRequest {
        token: token.clone(),
        workload_uuid: "swarm-1".to_string(),
        name: "swarm-1".to_string(),
        cpu_limit: 2,
        memory_limit_bytes: 1024 * 1024 * 1024,
        image_uri: "ghcr.io/microscaler/cylon-rootfs-ubuntu:latest".to_string(),
        mac_address: String::new(),
        runtime_class: "cylon-far".to_string(),
        runtime_config_json: Vec::new(),
    };

    node.execute_vm(Request::new(request.clone())).await?;
    let mut repeated = request;
    repeated.token = token_manager.generate_token("test-node-1")?;
    node.execute_vm(Request::new(repeated)).await?;
    assert_eq!(adapter.ensures.load(Ordering::SeqCst), 1);

    // A fresh daemon has no adapter_vms cache. The runtime class carried by
    // TeardownVM still routes the operation to the subordinate runtime.
    let (_restarted_context, restarted_telemetry, restarted_bidder) = setup_test_context()?;
    let restarted = AetherNodeImpl::new(
        "test-node-1".to_string(),
        "COMPUTE".to_string(),
        token_manager,
        restarted_telemetry,
        restarted_bidder,
        Arc::new(RealMigrationManager::new("127.0.0.1".to_string())),
        Arc::new(RealIscsiManager),
    )
    .with_runtime_registry(registry);
    let teardown_token = restarted.token_manager.generate_token("test-node-1")?;
    let response = restarted
        .teardown_vm(Request::new(TeardownVmRequest {
            token: teardown_token,
            workload_uuid: "swarm-1".to_string(),
            runtime_class: "cylon-far".to_string(),
        }))
        .await?;

    assert!(response.into_inner().success);
    assert_eq!(adapter.deletes.load(Ordering::SeqCst), 1);
    Ok(())
}
