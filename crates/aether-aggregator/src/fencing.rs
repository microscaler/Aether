// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! HA fencing: hard-power-off nodes that have dropped out of the cluster.
//!
//! When the registry prunes a node for missed heartbeats, its workloads must be
//! recovered elsewhere — but only *after* the dead node is guaranteed powered
//! off (STONITH), so a partitioned-but-alive node cannot keep writing to shared
//! storage. This module maps a pruned `node_id` (`"blade-N"`) to its chassis
//! slot and fences it through an [`aether_fence::ChassisManager`].

use crate::tie_breaker::parse_slot_number;
use aether_fence::ChassisManager;
use async_trait::async_trait;
use std::sync::Arc;

/// Out-of-band corroboration of a suspected-dead node before STONITH.
///
/// A missed heartbeat is ambiguous: a control-network partition looks identical
/// to a dead node, and fencing a node that's actually alive (or, worse,
/// re-placing its VM so two copies write the same LUN) is how you corrupt data.
/// An implementation consults an *independent* out-of-band signal — HPE iLO /
/// Redfish power state, or an HPE OneView SCMB health alert — to confirm the
/// node is really gone before the fencer powers it off.
///
/// The default (no corroborator) is classic unconditional STONITH. A production
/// `IloPowerCorroborator` / `OneViewCorroborator` would implement this to veto
/// fencing when the OOB path reports the node alive.
#[async_trait]
pub trait LivenessCorroborator: Send + Sync {
    /// Return `true` if the node is confirmed dead/unreachable and should be
    /// fenced; `false` to veto fencing (the node appears alive out-of-band).
    async fn confirm_dead(&self, node_id: &str) -> bool;
}

/// Fences cluster nodes via an out-of-band [`ChassisManager`] (e.g. HPE iLO),
/// optionally gated by a [`LivenessCorroborator`].
pub struct NodeFencer {
    chassis: Arc<dyn ChassisManager>,
    corroborator: Option<Arc<dyn LivenessCorroborator>>,
}

impl NodeFencer {
    /// Create a fencer backed by the given chassis controller. Without a
    /// corroborator, pruned nodes are fenced unconditionally (classic STONITH).
    pub fn new(chassis: Arc<dyn ChassisManager>) -> Self {
        Self {
            chassis,
            corroborator: None,
        }
    }

    /// Gate fencing on an out-of-band liveness check (iLO/Redfish/OneView), so a
    /// node the OOB path reports alive is not powered off on a false positive.
    pub fn with_corroborator(mut self, corroborator: Arc<dyn LivenessCorroborator>) -> Self {
        self.corroborator = Some(corroborator);
        self
    }

    /// Fence a single node by hard-powering-off its blade slot. The `node_id`
    /// must be of the form `"blade-N"`.
    pub async fn fence_node(&self, node_id: &str) -> Result<(), String> {
        let slot = parse_slot_number(node_id)?;
        let slot = u8::try_from(slot)
            .map_err(|_| format!("slot {slot} out of range for node {node_id}"))?;
        self.chassis
            .power_off(slot)
            .await
            .map_err(|e| e.to_string())
    }

    /// Fence every pruned node, best-effort. Failures are logged and skipped so
    /// one unreachable BMC can't stall recovery of the others. Returns the
    /// node_ids that were successfully fenced.
    pub async fn fence_pruned(&self, node_ids: &[String]) -> Vec<String> {
        let mut fenced = Vec::new();
        for id in node_ids {
            // Out-of-band veto: if a corroborator reports the node still alive,
            // skip the STONITH — a missed heartbeat alone is not proof of death.
            if let Some(corroborator) = &self.corroborator {
                if !corroborator.confirm_dead(id).await {
                    log::warn!(
                        "Fence vetoed for {id}: out-of-band check reports it alive; skipping STONITH"
                    );
                    continue;
                }
            }
            match self.fence_node(id).await {
                Ok(()) => {
                    log::warn!("Fenced (STONITH) node {id} before workload recovery");
                    fenced.push(id.clone());
                }
                Err(e) => log::error!("Failed to fence node {id}: {e}"),
            }
        }
        fenced
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use aether_fence::{MockChassisManager, PowerStatus};

    #[tokio::test]
    async fn fences_valid_blade_nodes() {
        let mock = Arc::new(MockChassisManager::new());
        let fencer = NodeFencer::new(mock.clone());

        let fenced = fencer
            .fence_pruned(&["blade-3".to_string(), "blade-8".to_string()])
            .await;

        assert_eq!(fenced, vec!["blade-3".to_string(), "blade-8".to_string()]);
        assert_eq!(
            mock.get_power_status(3).await.unwrap(),
            PowerStatus::PoweredOff
        );
        assert_eq!(
            mock.get_power_status(8).await.unwrap(),
            PowerStatus::PoweredOff
        );
    }

    #[tokio::test]
    async fn skips_unparseable_node_ids_without_failing_the_batch() {
        let mock = Arc::new(MockChassisManager::new());
        let fencer = NodeFencer::new(mock.clone());

        let fenced = fencer
            .fence_pruned(&["not-a-blade".to_string(), "blade-2".to_string()])
            .await;

        // The bad id is skipped; the valid one is still fenced.
        assert_eq!(fenced, vec!["blade-2".to_string()]);
        assert_eq!(
            mock.get_power_status(2).await.unwrap(),
            PowerStatus::PoweredOff
        );
    }

    #[tokio::test]
    async fn fence_node_errors_on_invalid_id() {
        let mock = Arc::new(MockChassisManager::new());
        let fencer = NodeFencer::new(mock);
        assert!(fencer.fence_node("node-99").await.is_err());
    }

    /// Corroborator that vetoes fencing for a fixed set of "alive" nodes.
    struct AliveList(Vec<String>);

    #[async_trait]
    impl LivenessCorroborator for AliveList {
        async fn confirm_dead(&self, node_id: &str) -> bool {
            // Dead (should fence) only if not on the alive list.
            !self.0.iter().any(|n| n == node_id)
        }
    }

    #[tokio::test]
    async fn corroborator_vetoes_fencing_of_live_nodes() {
        let mock = Arc::new(MockChassisManager::new());
        let fencer = NodeFencer::new(mock.clone())
            .with_corroborator(Arc::new(AliveList(vec!["blade-3".to_string()])));

        // blade-3 is reported alive out-of-band → vetoed; blade-8 is fenced.
        let fenced = fencer
            .fence_pruned(&["blade-3".to_string(), "blade-8".to_string()])
            .await;

        assert_eq!(fenced, vec!["blade-8".to_string()]);
        assert_eq!(
            mock.get_power_status(8).await.unwrap(),
            PowerStatus::PoweredOff
        );
        // The vetoed node was never acted upon — its slot stays at the default.
        assert_eq!(
            mock.get_power_status(3).await.unwrap(),
            PowerStatus::Unknown
        );
    }
}
