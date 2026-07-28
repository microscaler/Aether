// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use std::collections::HashMap;
use tokio::time::Instant;

/// Compute pool: blades that run lightweight (Firecracker) workloads.
pub const POOL_COMPUTE: &str = "COMPUTE";
/// Infra pool: nodes that run full (QEMU) VMs.
pub const POOL_INFRA: &str = "INFRA";
/// Storage pool: nodes that own the JBOD and serve iSCSI-exported ZVOLs. These
/// do **not** host workloads and must be excluded from the placement auction.
pub const POOL_STORAGE: &str = "STORAGE";

/// Metadata stored for each active registered node daemon.
#[derive(Clone, Debug)]
pub struct NodeInfo {
    /// Unique identifier for the blade node.
    pub node_id: String,
    /// Private control plane gRPC endpoint (mTLS).
    pub grpc_endpoint: String,
    /// Pool profile allocation: `COMPUTE`, `INFRA`, or `STORAGE`.
    pub pool: String,
    /// Ephemeral attestation token for heartbeat and commands.
    pub token: String,
    /// Timestamp of last received heartbeat.
    pub last_seen_heartbeat: Instant,
}

/// In-memory thread-safe registry mapping node IDs to their active metadata.
#[derive(Default)]
pub struct NodeRegistry {
    nodes: HashMap<String, NodeInfo>,
}

impl NodeRegistry {
    /// Creates a new empty NodeRegistry.
    pub fn new() -> Self {
        Self {
            nodes: HashMap::new(),
        }
    }

    /// Registers or updates a blade node in the registry.
    pub fn register(
        &mut self,
        node_id: String,
        grpc_endpoint: String,
        pool: String,
        token: String,
    ) {
        let node_info = NodeInfo {
            node_id: node_id.clone(),
            grpc_endpoint,
            pool,
            token,
            last_seen_heartbeat: Instant::now(),
        };
        self.nodes.insert(node_id, node_info);
    }

    /// Renews the heartbeat lease of a node, verifying its token.
    pub fn renew_heartbeat(&mut self, node_id: &str, token: &str) -> Result<(), String> {
        if let Some(node) = self.nodes.get_mut(node_id) {
            if node.token == token {
                node.last_seen_heartbeat = Instant::now();
                Ok(())
            } else {
                Err("Token verification failed".to_string())
            }
        } else {
            Err("Node is not registered".to_string())
        }
    }

    /// Deregisters and removes a node from the registry.
    pub fn deregister(&mut self, node_id: &str) -> Option<NodeInfo> {
        self.nodes.remove(node_id)
    }

    /// Prunes any nodes that have not reported a heartbeat within the specified duration threshold.
    /// Returns the list of pruned node IDs.
    pub fn prune_inactive_nodes(&mut self, threshold: std::time::Duration) -> Vec<String> {
        let now = Instant::now();
        let mut pruned = Vec::new();
        self.nodes.retain(|node_id, node| {
            if now.saturating_duration_since(node.last_seen_heartbeat) > threshold {
                pruned.push(node_id.clone());
                false
            } else {
                true
            }
        });
        pruned
    }

    /// Returns a list of currently active nodes.
    pub fn get_active_nodes(&self) -> Vec<NodeInfo> {
        self.nodes.values().cloned().collect()
    }

    /// Returns the active nodes in a given pool (e.g. [`POOL_STORAGE`]).
    pub fn nodes_in_pool(&self, pool: &str) -> Vec<NodeInfo> {
        self.nodes
            .values()
            .filter(|n| n.pool == pool)
            .cloned()
            .collect()
    }

    /// Returns nodes eligible to host workloads (everything but [`POOL_STORAGE`]).
    /// Used by the placement auction so storage nodes are never bid.
    pub fn schedulable_nodes(&self) -> Vec<NodeInfo> {
        self.nodes
            .values()
            .filter(|n| n.pool != POOL_STORAGE)
            .cloned()
            .collect()
    }

    /// Pick one active node from `pool`, deterministically (lowest node id), or
    /// `None` if the pool is empty. Used to resolve a storage node for volume
    /// provisioning.
    pub fn pick_in_pool(&self, pool: &str) -> Option<NodeInfo> {
        self.nodes
            .values()
            .filter(|n| n.pool == pool)
            .min_by(|a, b| a.node_id.cmp(&b.node_id))
            .cloned()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_node_registration_and_renewal() {
        let mut registry = NodeRegistry::new();
        let node_id = "blade-01".to_string();
        let token = "token_123".to_string();

        registry.register(
            node_id.clone(),
            "https://127.0.0.1:50052".to_string(),
            "COMPUTE".to_string(),
            token.clone(),
        );

        let active = registry.get_active_nodes();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].node_id, node_id);

        // Heartbeat renewal
        assert!(registry.renew_heartbeat(&node_id, &token).is_ok());

        // Heartbeat renewal with wrong token fails
        assert!(registry.renew_heartbeat(&node_id, "wrong_token").is_err());

        // Heartbeat renewal with unregistered node fails
        assert!(registry.renew_heartbeat("blade-02", &token).is_err());
    }

    #[test]
    fn test_node_pruning() {
        let mut registry = NodeRegistry::new();
        let node_id = "blade-01".to_string();
        let token = "token_123".to_string();

        registry.register(
            node_id.clone(),
            "https://127.0.0.1:50052".to_string(),
            "COMPUTE".to_string(),
            token,
        );

        // Pruning with 0 threshold should prune immediately
        let pruned = registry.prune_inactive_nodes(Duration::from_secs(0));
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0], node_id);
        assert_eq!(registry.get_active_nodes().len(), 0);
    }

    #[test]
    fn test_node_deregistration() {
        let mut registry = NodeRegistry::new();
        let node_id = "blade-01".to_string();
        let token = "token_123".to_string();

        registry.register(
            node_id.clone(),
            "https://127.0.0.1:50052".to_string(),
            "COMPUTE".to_string(),
            token,
        );

        assert_eq!(registry.get_active_nodes().len(), 1);
        let removed = registry.deregister(&node_id);
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().node_id, node_id);
        assert_eq!(registry.get_active_nodes().len(), 0);

        // Deregistering non-existent node returns None
        assert!(registry.deregister("blade-02").is_none());
    }

    #[test]
    fn pool_aware_lookups() {
        let mut registry = NodeRegistry::new();
        registry.register(
            "blade-01".to_string(),
            "https://c1:50052".to_string(),
            POOL_COMPUTE.to_string(),
            "t".to_string(),
        );
        registry.register(
            "storage-02".to_string(),
            "https://s2:50052".to_string(),
            POOL_STORAGE.to_string(),
            "t".to_string(),
        );
        registry.register(
            "storage-01".to_string(),
            "https://s1:50052".to_string(),
            POOL_STORAGE.to_string(),
            "t".to_string(),
        );

        // Storage nodes are excluded from scheduling.
        let schedulable = registry.schedulable_nodes();
        assert_eq!(schedulable.len(), 1);
        assert_eq!(schedulable[0].node_id, "blade-01");

        assert_eq!(registry.nodes_in_pool(POOL_STORAGE).len(), 2);

        // pick_in_pool is deterministic: lowest node id.
        let picked = registry.pick_in_pool(POOL_STORAGE).unwrap();
        assert_eq!(picked.node_id, "storage-01");
        assert_eq!(picked.grpc_endpoint, "https://s1:50052");

        assert!(registry.pick_in_pool("NONEXISTENT").is_none());
    }
}
