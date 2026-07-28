// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! iSCSI **target** (export) management for storage nodes.
//!
//! This is the server-side counterpart to [`crate::storage::iscsi`] (which is
//! the compute-blade *initiator* side). A storage node provisions ZVOLs and
//! exports each as an iSCSI LUN behind a target IQN on the storage fabric
//! (VLAN 11); compute blades then log in as initiators and attach the LUN.
//!
//! The [`IscsiTargetManager`] trait abstracts the LIO/`targetcli` backend so the
//! storage-node orchestration ([`crate::storage::node`]) is unit-testable with
//! [`MockIscsiTargetManager`]; [`RealIscsiTargetManager`] is the thin
//! `targetcli` shell-out for Linux deployments.

use async_trait::async_trait;
use std::io;

/// Manages iSCSI targets and their exported LUNs on a storage node.
#[async_trait]
pub trait IscsiTargetManager: Send + Sync {
    /// Ensure an iSCSI target with `iqn` exists (idempotent).
    async fn create_target(&self, iqn: &str) -> io::Result<()>;

    /// Export `backing_device` (e.g. `/dev/zvol/tank/vm-abc`) as a LUN under
    /// `iqn`. Returns the assigned LUN number.
    async fn export_lun(&self, iqn: &str, backing_device: &str) -> io::Result<u32>;

    /// Tear down the target `iqn` and all of its LUNs (idempotent).
    async fn delete_target(&self, iqn: &str) -> io::Result<()>;
}

// ---------------------------------------------------------------------------
// Mock (in-memory) — used by tests and dev.
// ---------------------------------------------------------------------------

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

/// In-memory [`IscsiTargetManager`] for development and tests. Records targets
/// and the backing devices exported under each, with no real LIO/kernel state.
pub struct MockIscsiTargetManager {
    /// iqn -> ordered list of backing devices (LUN N is index N).
    targets: Arc<Mutex<HashMap<String, Vec<String>>>>,
}

impl Default for MockIscsiTargetManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MockIscsiTargetManager {
    /// Create an empty mock target manager.
    pub fn new() -> Self {
        Self {
            targets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Backing devices currently exported under `iqn` (test introspection).
    pub async fn exported_luns(&self, iqn: &str) -> Vec<String> {
        self.targets
            .lock()
            .await
            .get(iqn)
            .cloned()
            .unwrap_or_default()
    }

    /// Number of targets currently defined (test introspection).
    pub async fn target_count(&self) -> usize {
        self.targets.lock().await.len()
    }
}

#[async_trait]
impl IscsiTargetManager for MockIscsiTargetManager {
    async fn create_target(&self, iqn: &str) -> io::Result<()> {
        self.targets
            .lock()
            .await
            .entry(iqn.to_string())
            .or_default();
        Ok(())
    }

    async fn export_lun(&self, iqn: &str, backing_device: &str) -> io::Result<u32> {
        let mut targets = self.targets.lock().await;
        let luns = targets.entry(iqn.to_string()).or_default();
        luns.push(backing_device.to_string());
        Ok((luns.len() - 1) as u32)
    }

    async fn delete_target(&self, iqn: &str) -> io::Result<()> {
        self.targets.lock().await.remove(iqn);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Real (LIO / targetcli) — the production export path.
// ---------------------------------------------------------------------------

/// Production [`IscsiTargetManager`] backed by LIO via the `targetcli` CLI.
///
/// One block backstore and one LUN per target, keyed by the IQN's unique
/// suffix. Runs on a blocking thread like the rest of this crate's shell-outs.
/// Not exercised by unit tests (requires a configured LIO kernel target).
pub struct RealIscsiTargetManager;

impl RealIscsiTargetManager {
    /// Derive a `targetcli` block backstore name from an IQN (its suffix after
    /// the last `:` / `.`), sanitised to a safe identifier.
    fn backstore_name(iqn: &str) -> String {
        let tail = iqn.rsplit(|c| c == ':' || c == '.').next().unwrap_or(iqn);
        tail.chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect()
    }

    /// Run one `targetcli <args...>` invocation, mapping failure to an io error.
    fn run_targetcli(args: &[String]) -> io::Result<()> {
        let status = std::process::Command::new("targetcli").args(args).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "targetcli {} failed",
                args.join(" ")
            )))
        }
    }
}

#[async_trait]
impl IscsiTargetManager for RealIscsiTargetManager {
    async fn create_target(&self, iqn: &str) -> io::Result<()> {
        let iqn = iqn.to_string();
        tokio::task::spawn_blocking(move || {
            Self::run_targetcli(&["/iscsi".to_string(), "create".to_string(), iqn.clone()])?;
            // Demo-mode ACLs: allow initiators without per-node CHAP for now.
            Self::run_targetcli(&[
                format!("/iscsi/{iqn}/tpg1"),
                "set".to_string(),
                "attribute".to_string(),
                "authentication=0".to_string(),
                "generate_node_acls=1".to_string(),
                "demo_mode_write_protect=0".to_string(),
            ])?;
            Ok(())
        })
        .await?
    }

    async fn export_lun(&self, iqn: &str, backing_device: &str) -> io::Result<u32> {
        let iqn = iqn.to_string();
        let device = backing_device.to_string();
        tokio::task::spawn_blocking(move || {
            let backstore = Self::backstore_name(&iqn);
            Self::run_targetcli(&[
                "/backstores/block".to_string(),
                "create".to_string(),
                format!("name={backstore}"),
                format!("dev={device}"),
            ])?;
            Self::run_targetcli(&[
                format!("/iscsi/{iqn}/tpg1/luns"),
                "create".to_string(),
                format!("/backstores/block/{backstore}"),
            ])?;
            Ok(0)
        })
        .await?
    }

    async fn delete_target(&self, iqn: &str) -> io::Result<()> {
        let iqn = iqn.to_string();
        tokio::task::spawn_blocking(move || {
            let backstore = Self::backstore_name(&iqn);
            // Best-effort teardown: remove the target, then its backstore.
            let _ = Self::run_targetcli(&[
                "/iscsi".to_string(),
                "delete".to_string(),
                iqn.clone(),
            ]);
            let _ = Self::run_targetcli(&[
                "/backstores/block".to_string(),
                "delete".to_string(),
                backstore,
            ]);
            Ok(())
        })
        .await?
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn mock_create_export_and_delete() {
        let mgr = MockIscsiTargetManager::new();
        let iqn = "iqn.2025-01.io.microscaler:vm-abc";

        mgr.create_target(iqn).await.unwrap();
        assert_eq!(mgr.target_count().await, 1);
        assert!(mgr.exported_luns(iqn).await.is_empty());

        let lun = mgr.export_lun(iqn, "/dev/zvol/tank/vm-abc").await.unwrap();
        assert_eq!(lun, 0, "first LUN is 0");
        assert_eq!(mgr.exported_luns(iqn).await, vec!["/dev/zvol/tank/vm-abc"]);

        let lun2 = mgr.export_lun(iqn, "/dev/zvol/tank/data").await.unwrap();
        assert_eq!(lun2, 1, "second LUN increments");

        mgr.delete_target(iqn).await.unwrap();
        assert_eq!(mgr.target_count().await, 0);
    }

    #[tokio::test]
    async fn mock_create_target_is_idempotent() {
        let mgr = MockIscsiTargetManager::new();
        let iqn = "iqn.2025-01.io.microscaler:v1";
        mgr.create_target(iqn).await.unwrap();
        mgr.export_lun(iqn, "/dev/zvol/tank/v1").await.unwrap();
        // Re-creating must not wipe existing LUNs.
        mgr.create_target(iqn).await.unwrap();
        assert_eq!(mgr.exported_luns(iqn).await.len(), 1);
        assert_eq!(mgr.target_count().await, 1);
    }

    #[test]
    fn backstore_name_is_derived_from_iqn_suffix() {
        assert_eq!(
            RealIscsiTargetManager::backstore_name("iqn.2025-01.io.microscaler:vm-abc"),
            "vm-abc"
        );
    }
}
