// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Workload placement registry.
//!
//! Records which node currently runs each workload, together with the request
//! spec needed to re-place it elsewhere. This is the state that closes the
//! scheduling loop (the aggregator can otherwise broadcast bids and pick a
//! winner, but never remembers the outcome) and is the prerequisite for HA
//! recovery: when a node is fenced, [`PlacementRegistry::workloads_on_node`]
//! yields exactly the orphaned workloads that must be re-auctioned elsewhere.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// A recorded workload placement: which node runs a workload, plus the request
/// spec required to re-auction and re-launch it on another node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementRecord {
    /// Stable workload identifier (matches the VM's `workload_uuid`).
    pub workload_uuid: String,
    /// Node currently running the workload.
    pub node_id: String,
    /// Current node control endpoint. Observational and replaceable.
    pub node_endpoint: String,
    /// Requested vCPUs.
    pub cpu_request: i32,
    /// Requested memory in bytes.
    pub memory_request_bytes: i64,
    /// Requested disk in bytes.
    pub disk_request_bytes: i64,
    /// Human-readable workload name.
    pub name: String,
    /// Backing image URI (e.g. a ZVOL/iSCSI reference).
    pub image_uri: String,
    /// Stable MAC address. Preserved across recovery so DCops resolves the same
    /// IP (via its DHCP reservation) when the VM is re-launched on a new node.
    pub mac_address: String,
    /// Runtime adapter selected by the northbound workload contract.
    pub runtime_class: String,
    /// Non-secret runtime configuration passed to the node adapter.
    pub runtime_config_json: Vec<u8>,
    /// Nodes excluded by caller policy or recovery fencing.
    pub excluded_node_ids: Vec<String>,
    /// Optional group that must not colocate on one node.
    pub anti_affinity_group: String,
    /// Infrastructure-only labels retained for reconciliation and audit.
    pub labels: HashMap<String, String>,
    /// Last observed guest IP.
    pub ip_address: String,
    /// Last runtime diagnostic.
    pub message: String,
}

/// In-memory map of `workload_uuid -> PlacementRecord`.
///
/// Like [`crate::registry::NodeRegistry`], this holds a plain map; callers wrap
/// it in `Arc<RwLock<..>>` for shared, concurrent access.
#[derive(Debug, Default)]
pub struct PlacementRegistry {
    placements: HashMap<String, PlacementRecord>,
}

impl PlacementRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Record (or overwrite) a workload's placement.
    pub fn record(&mut self, record: PlacementRecord) {
        self.placements.insert(record.workload_uuid.clone(), record);
    }

    /// Remove a placement (e.g. on teardown), returning it if present.
    pub fn remove(&mut self, workload_uuid: &str) -> Option<PlacementRecord> {
        self.placements.remove(workload_uuid)
    }

    /// Look up a single placement.
    pub fn get(&self, workload_uuid: &str) -> Option<&PlacementRecord> {
        self.placements.get(workload_uuid)
    }

    /// All workloads currently placed on `node_id`. When that node is fenced,
    /// these are the orphans that must be re-auctioned.
    pub fn workloads_on_node(&self, node_id: &str) -> Vec<PlacementRecord> {
        self.placements
            .values()
            .filter(|p| p.node_id == node_id)
            .cloned()
            .collect()
    }

    /// Reassign a workload to a new node after a successful re-auction.
    /// Returns an error if the workload is not currently placed.
    pub fn reassign(&mut self, workload_uuid: &str, new_node_id: &str) -> Result<(), String> {
        match self.placements.get_mut(workload_uuid) {
            Some(record) => {
                record.node_id = new_node_id.to_string();
                Ok(())
            }
            None => Err(format!("Workload not placed: {workload_uuid}")),
        }
    }

    /// Replace all observational placement/runtime fields after recovery.
    pub fn reassign_observed(
        &mut self,
        workload_uuid: &str,
        node_id: &str,
        node_endpoint: &str,
        ip_address: &str,
        mac_address: &str,
        message: &str,
    ) -> Result<(), String> {
        let record = self
            .placements
            .get_mut(workload_uuid)
            .ok_or_else(|| format!("Workload not placed: {workload_uuid}"))?;
        record.node_id = node_id.to_string();
        record.node_endpoint = node_endpoint.to_string();
        record.ip_address = ip_address.to_string();
        if !mac_address.is_empty() {
            record.mac_address = mac_address.to_string();
        }
        record.message = message.to_string();
        Ok(())
    }

    /// Nodes currently hosting another workload in an anti-affinity group.
    pub fn nodes_in_anti_affinity_group(&self, group: &str) -> Vec<String> {
        if group.is_empty() {
            return Vec::new();
        }
        self.placements
            .values()
            .filter(|record| record.anti_affinity_group == group)
            .map(|record| record.node_id.clone())
            .filter(|node_id| !node_id.is_empty())
            .collect()
    }

    /// Number of recorded placements.
    pub fn len(&self) -> usize {
        self.placements.len()
    }

    /// Whether there are no recorded placements.
    pub fn is_empty(&self) -> bool {
        self.placements.is_empty()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn record(uuid: &str, node: &str) -> PlacementRecord {
        PlacementRecord {
            workload_uuid: uuid.to_string(),
            node_id: node.to_string(),
            node_endpoint: format!("https://{node}:50052"),
            cpu_request: 2,
            memory_request_bytes: 4 * 1024 * 1024 * 1024,
            disk_request_bytes: 20 * 1024 * 1024 * 1024,
            name: format!("vm-{uuid}"),
            image_uri: "iscsi://10.11.0.10/iqn.aether:vol1".to_string(),
            mac_address: "52:54:00:00:00:01".to_string(),
            runtime_class: String::new(),
            runtime_config_json: Vec::new(),
            excluded_node_ids: Vec::new(),
            anti_affinity_group: String::new(),
            labels: HashMap::new(),
            ip_address: String::new(),
            message: String::new(),
        }
    }

    #[test]
    fn record_and_get_roundtrip() {
        let mut reg = PlacementRegistry::new();
        assert!(reg.is_empty());
        reg.record(record("w1", "blade-3"));
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get("w1").unwrap().node_id, "blade-3");
        assert!(reg.get("missing").is_none());
    }

    #[test]
    fn record_overwrites_same_uuid() {
        let mut reg = PlacementRegistry::new();
        reg.record(record("w1", "blade-3"));
        reg.record(record("w1", "blade-4"));
        assert_eq!(reg.len(), 1);
        assert_eq!(reg.get("w1").unwrap().node_id, "blade-4");
    }

    #[test]
    fn remove_returns_and_deletes() {
        let mut reg = PlacementRegistry::new();
        reg.record(record("w1", "blade-3"));
        let removed = reg.remove("w1").unwrap();
        assert_eq!(removed.node_id, "blade-3");
        assert!(reg.is_empty());
        assert!(reg.remove("w1").is_none());
    }

    #[test]
    fn workloads_on_node_returns_only_that_nodes_orphans() {
        let mut reg = PlacementRegistry::new();
        reg.record(record("w1", "blade-3"));
        reg.record(record("w2", "blade-3"));
        reg.record(record("w3", "blade-8"));

        let mut orphans: Vec<String> = reg
            .workloads_on_node("blade-3")
            .into_iter()
            .map(|p| p.workload_uuid)
            .collect();
        orphans.sort();
        assert_eq!(orphans, vec!["w1".to_string(), "w2".to_string()]);

        assert!(reg.workloads_on_node("blade-16").is_empty());
    }

    #[test]
    fn reassign_moves_placement_and_rejects_unknown() {
        let mut reg = PlacementRegistry::new();
        reg.record(record("w1", "blade-3"));

        reg.reassign("w1", "blade-9").unwrap();
        assert_eq!(reg.get("w1").unwrap().node_id, "blade-9");
        // After reassignment the workload is no longer an orphan of blade-3.
        assert!(reg.workloads_on_node("blade-3").is_empty());
        assert_eq!(reg.workloads_on_node("blade-9").len(), 1);

        assert!(reg.reassign("ghost", "blade-1").is_err());
    }
}
