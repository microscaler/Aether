// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use std::net::SocketAddr;
use std::sync::Arc;
use tonic::transport::Server;
use tonic::Request;

use aether_auth::mtls::load_runtime_mtls;
use aether_auth::proto::aether_aggregator_client::AetherAggregatorClient;
use aether_auth::proto::aether_node_server::AetherNodeServer;
use aether_auth::proto::aether_storage_server::AetherStorageServer;
use aether_auth::proto::RegisterNodeRequest;
use aether_auth::token::{load_runtime_token_secret, TokenManager};
use aetherd::AetherNodeImpl;
use tonic::transport::{ClientTlsConfig, ServerTlsConfig};

#[tokio::main]
#[allow(clippy::unwrap_used)] // Allowed strictly on entrypoint startup path
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::init();
    let node_id = std::env::var("AETHER_NODE_ID").unwrap_or_else(|_| "blade-01".to_string());
    let local_addr: SocketAddr = std::env::var("AETHER_LISTEN_ADDR")
        .unwrap_or_else(|_| "127.0.0.1:50052".to_string())
        .parse()?;

    let runtime_tls = load_runtime_mtls("AETHER_AGGREGATOR_TLS_SERVER_NAME", "aether-aggregator")
        .map_err(std::io::Error::other)?
        .ok_or_else(|| {
            std::io::Error::other("Aether runtime mTLS certificate paths are not configured")
        })?;
    let client_tls_config = runtime_tls.client;
    let server_tls_config = runtime_tls.server;

    let token_manager = Arc::new(TokenManager::new(
        load_runtime_token_secret(true).map_err(std::io::Error::other)?,
    ));

    // Storage-node role: serve the AetherStorage provisioning service instead of
    // the compute node service. Selected by AETHER_ROLE=storage.
    if std::env::var("AETHER_ROLE").as_deref() == Ok("storage") {
        return run_storage_node(
            local_addr,
            server_tls_config,
            client_tls_config,
            token_manager,
        )
        .await;
    }

    let pool = std::env::var("AETHER_POOL").unwrap_or_else(|_| "COMPUTE".to_string());
    let telemetry_collector = Arc::new(aetherd::telemetry::TelemetryCollector::new(
        aetherd::telemetry::TelemetryConfig::default(),
    ));
    let bidder = Arc::new(aetherd::bidder::Bidder::new(
        aetherd::bidder::BidderConfig::default(),
    ));
    let migration_manager = Arc::new(aetherd::migration::RealMigrationManager::new_full(
        "127.0.0.1".to_string(),
        b"aether-migration-secret".to_vec(),
        String::new(),
        String::new(),
        String::new(),
    ));
    let iscsi_manager = Arc::new(aetherd::storage::iscsi::RealIscsiManager);

    let mut runtime_registry = aetherd::runtime::RuntimeRegistry::new();
    if std::env::var_os("AETHER_CYLON_FAR_ENDPOINT").is_some() {
        let adapter = aetherd::runtime::cylon_far::CylonFarAdapter::from_env()?;
        runtime_registry.register("cylon-far", Arc::new(adapter));
        log::info!("enabled node-local cylon-far runtime adapter");
    }

    // Expose Node Daemon Server API
    let daemon_service = AetherNodeImpl::new(
        node_id.clone(),
        pool.clone(),
        token_manager.clone(),
        telemetry_collector,
        bidder,
        migration_manager,
        iscsi_manager,
    )
    .with_runtime_registry(Arc::new(runtime_registry));

    println!("Starting Aether Node Daemon on {local_addr}");
    let server_handle = tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(server_tls_config)
            .unwrap()
            .add_service(AetherNodeServer::new(daemon_service))
            .serve(local_addr)
            .await;
    });

    // Briefly sleep to ensure Server starts
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    // Connect to Aggregator Client
    let aggregator_endpoint = std::env::var("AETHER_AGGREGATOR_ENDPOINT")
        .unwrap_or_else(|_| "https://127.0.0.1:50051".to_string());
    let channel = tonic::transport::Channel::from_shared(aggregator_endpoint)?
        .tls_config(client_tls_config)?
        .connect()
        .await?;

    let mut client = AetherAggregatorClient::new(channel);
    let registration = client
        .register_node(Request::new(RegisterNodeRequest {
            node_id: node_id.clone(),
            grpc_endpoint: std::env::var("AETHER_GRPC_ENDPOINT")
                .unwrap_or_else(|_| format!("https://{local_addr}")),
            pool: pool.clone(),
        }))
        .await?
        .into_inner();
    println!(
        "Registered with Aggregator (success={})",
        registration.success
    );

    // Keep the lease alive: without heartbeats the aggregator prunes and fences
    // this node (STONITH). Runs for the life of the process.
    let _heartbeat = aetherd::heartbeat::spawn_heartbeat(
        client.clone(),
        node_id.clone(),
        registration.token,
        aetherd::heartbeat::DEFAULT_HEARTBEAT_INTERVAL,
    );

    // Join and block on server handle
    let _ = server_handle.await;
    Ok(())
}

/// Run the storage-node role: provision/export ZVOLs over the `AetherStorage`
/// service. Backend selection comes from the environment:
/// `AETHER_ZFS_POOL`, `AETHER_ISCSI_PORTAL`, `AETHER_IQN_PREFIX`, and the
/// `AETHER_REPL_STANDBY_HOST`/`_USER` pair that (when set) wraps the ZVOL manager
/// with replication so every provisioned volume is mirrored to a standby.
#[allow(clippy::unwrap_used)] // Entrypoint startup path.
async fn run_storage_node(
    local_addr: SocketAddr,
    server_tls_config: ServerTlsConfig,
    client_tls_config: ClientTlsConfig,
    token_manager: Arc<TokenManager>,
) -> Result<(), Box<dyn std::error::Error>> {
    use aetherd::storage::iscsi_target::{IscsiTargetManager, RealIscsiTargetManager};
    use aetherd::storage::node::{StorageNode, StorageNodeConfig};
    use aetherd::storage::replication::{
        RealSnapshotTransport, ReplicatingZvolManager, ReplicationConfig, ReplicationManager,
        SystemClock,
    };
    use aetherd::storage::ZvolManager;

    let node_id = std::env::var("AETHER_NODE_ID").unwrap_or_else(|_| "storage-01".to_string());
    let zfs_pool = std::env::var("AETHER_ZFS_POOL").unwrap_or_else(|_| "tank".to_string());
    let portal = std::env::var("AETHER_ISCSI_PORTAL").unwrap_or_else(|_| format!("{local_addr}"));
    let iqn_prefix = std::env::var("AETHER_IQN_PREFIX")
        .unwrap_or_else(|_| "iqn.2025-01.io.microscaler".to_string());
    let grpc_endpoint =
        std::env::var("AETHER_GRPC_ENDPOINT").unwrap_or_else(|_| format!("https://{local_addr}"));
    let aggregator_endpoint = std::env::var("AETHER_AGGREGATOR_ENDPOINT")
        .unwrap_or_else(|_| "https://127.0.0.1:50051".to_string());

    #[cfg(all(target_os = "linux", not(tarpaulin)))]
    let base_zvols: Arc<dyn ZvolManager> =
        Arc::new(aetherd::storage::zfs::RealZvolManager::new(zfs_pool));
    #[cfg(not(all(target_os = "linux", not(tarpaulin))))]
    let base_zvols: Arc<dyn ZvolManager> =
        Arc::new(aetherd::storage::zfs::MockZvolManager::try_new(zfs_pool)?);

    // Wrap with replication when a standby host is configured (EPIC-06.4).
    let zvols: Arc<dyn ZvolManager> = match std::env::var("AETHER_REPL_STANDBY_HOST") {
        Ok(host) if !host.is_empty() => {
            let user =
                std::env::var("AETHER_REPL_STANDBY_USER").unwrap_or_else(|_| "aether".to_string());
            let manager = Arc::new(ReplicationManager::new(
                base_zvols.clone(),
                Arc::new(RealSnapshotTransport),
                Arc::new(SystemClock),
                ReplicationConfig::new(host.clone(), user),
            ));
            println!("Storage node: replication enabled to standby {host}");
            Arc::new(ReplicatingZvolManager::new(base_zvols, manager))
        }
        _ => base_zvols,
    };

    let targets: Arc<dyn IscsiTargetManager> = Arc::new(RealIscsiTargetManager);
    let storage = Arc::new(StorageNode::new(
        zvols,
        targets,
        StorageNodeConfig::new(portal, iqn_prefix),
    ));
    let service =
        aetherd::storage_service::AetherStorageImpl::new(node_id.clone(), token_manager, storage);

    println!("Starting Aether Storage Node on {local_addr}");
    let server_handle = tokio::spawn(async move {
        let _ = Server::builder()
            .tls_config(server_tls_config)
            .unwrap()
            .add_service(AetherStorageServer::new(service))
            .serve(local_addr)
            .await;
    });

    // Give the server a moment to bind, then register with the aggregator as a
    // STORAGE-pool node so it is discoverable for provisioning but excluded from
    // the placement auction.
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
    let channel = tonic::transport::Channel::from_shared(aggregator_endpoint)?
        .tls_config(client_tls_config)?
        .connect()
        .await?;
    let mut client = AetherAggregatorClient::new(channel);
    let registration = client
        .register_node(Request::new(RegisterNodeRequest {
            node_id: node_id.clone(),
            grpc_endpoint,
            pool: "STORAGE".to_string(),
        }))
        .await?
        .into_inner();
    println!("Storage node registered (success={})", registration.success);

    // Keep the lease alive so the storage node isn't pruned from the registry
    // (which would make it undiscoverable for provisioning).
    let _heartbeat = aetherd::heartbeat::spawn_heartbeat(
        client.clone(),
        node_id,
        registration.token,
        aetherd::heartbeat::DEFAULT_HEARTBEAT_INTERVAL,
    );

    let _ = server_handle.await;
    Ok(())
}
