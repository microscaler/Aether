// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Storage-node volume provisioning.
//!
//! A storage node owns the JBOD and turns raw capacity into network-attached VM
//! disks: it carves a ZVOL, exports it as an iSCSI LUN on the storage fabric,
//! and returns the `iscsi://<portal>/<iqn>` URI. That URI is exactly what the
//! aggregator passes as a workload's `image_uri` and what a compute blade's
//! `execute_vm` already knows how to log into (see [`crate::storage::iscsi`]).
//!
//! HA replication is orthogonal: wrap the injected [`ZvolManager`] with
//! [`crate::storage::replication::ReplicatingZvolManager`] and provisioning a
//! volume automatically begins replicating it to a standby — [`StorageNode`]
//! itself stays replication-agnostic.

use crate::storage::iscsi_target::IscsiTargetManager;
use crate::storage::ZvolManager;
use std::io;
use std::sync::Arc;

/// Static identity of a storage node on the fabric.
#[derive(Debug, Clone)]
pub struct StorageNodeConfig {
    /// iSCSI portal `<ip>:<port>` initiators connect to (e.g. `10.0.11.9:3260`).
    pub portal: String,
    /// IQN prefix (naming authority), e.g. `iqn.2025-01.io.microscaler`. The
    /// per-volume IQN is `<prefix>:<volume>`.
    pub iqn_prefix: String,
}

impl StorageNodeConfig {
    /// Create a config from the portal and IQN prefix.
    pub fn new(portal: impl Into<String>, iqn_prefix: impl Into<String>) -> Self {
        Self {
            portal: portal.into(),
            iqn_prefix: iqn_prefix.into(),
        }
    }
}

/// The result of provisioning a volume: everything a caller needs to attach it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeHandle {
    /// ZVOL name.
    pub name: String,
    /// Backing block device on the storage node (e.g. `/dev/zvol/tank/vm-abc`).
    pub device_path: String,
    /// Target IQN the LUN is exported behind.
    pub iqn: String,
    /// `iscsi://<portal>/<iqn>` URI for use as a workload `image_uri`.
    pub iscsi_uri: String,
}

/// Provisions and de-provisions network-attached VM disks on a storage node.
pub struct StorageNode {
    zvols: Arc<dyn ZvolManager>,
    targets: Arc<dyn IscsiTargetManager>,
    config: StorageNodeConfig,
}

impl StorageNode {
    /// Create a storage node over a ZVOL manager, an iSCSI target manager, and
    /// this node's fabric identity. Pass a
    /// [`crate::storage::replication::ReplicatingZvolManager`] as `zvols` to get
    /// automatic HA replication of every provisioned volume.
    pub fn new(
        zvols: Arc<dyn ZvolManager>,
        targets: Arc<dyn IscsiTargetManager>,
        config: StorageNodeConfig,
    ) -> Self {
        Self {
            zvols,
            targets,
            config,
        }
    }

    /// Build the per-volume IQN, sanitising `name` to the IQN charset.
    fn iqn_for(&self, name: &str) -> String {
        let suffix: String = name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '.' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        format!("{}:{}", self.config.iqn_prefix, suffix)
    }

    /// Provision a `size_bytes` volume named `name`: create the ZVOL, export it
    /// as an iSCSI LUN, and return its attach details. If ZVOL creation succeeds
    /// but export fails, the ZVOL is best-effort destroyed so we don't leak it.
    pub async fn provision_volume(&self, name: &str, size_bytes: u64) -> io::Result<VolumeHandle> {
        let device_path = self.zvols.create_zvol(name, size_bytes).await?;
        let iqn = self.iqn_for(name);

        if let Err(e) = self.export(&iqn, &device_path).await {
            // Roll back the ZVOL so a failed export doesn't orphan storage.
            let _ = self.zvols.destroy_zvol(name).await;
            return Err(e);
        }

        let iscsi_uri = format!("iscsi://{}/{}", self.config.portal, iqn);
        log::info!("provisioned volume {name} -> {iscsi_uri}");
        Ok(VolumeHandle {
            name: name.to_string(),
            device_path,
            iqn,
            iscsi_uri,
        })
    }

    /// Create the target and export the device as a LUN.
    async fn export(&self, iqn: &str, device_path: &str) -> io::Result<()> {
        self.targets.create_target(iqn).await?;
        self.targets.export_lun(iqn, device_path).await?;
        Ok(())
    }

    /// De-provision `name`: tear down its iSCSI target, then destroy the ZVOL
    /// (which also stops replication when a replicating manager is in use). The
    /// target teardown is best-effort so a stale export never blocks reclaiming
    /// the underlying storage.
    pub async fn deprovision_volume(&self, name: &str) -> io::Result<()> {
        let iqn = self.iqn_for(name);
        let _ = self.targets.delete_target(&iqn).await;
        self.zvols.destroy_zvol(name).await?;
        log::info!("deprovisioned volume {name}");
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;
    use crate::storage::iscsi_target::MockIscsiTargetManager;
    use crate::storage::zfs::MockZvolManager;

    fn config() -> StorageNodeConfig {
        StorageNodeConfig::new("10.0.11.9:3260", "iqn.2025-01.io.microscaler")
    }

    #[tokio::test]
    async fn provision_creates_zvol_exports_lun_and_returns_uri() {
        let zvols = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
        let targets = Arc::new(MockIscsiTargetManager::new());
        let node = StorageNode::new(zvols, targets.clone(), config());

        let handle = node.provision_volume("vm-abc", 8192).await.unwrap();

        assert_eq!(handle.iqn, "iqn.2025-01.io.microscaler:vm-abc");
        assert_eq!(
            handle.iscsi_uri,
            "iscsi://10.0.11.9:3260/iqn.2025-01.io.microscaler:vm-abc"
        );
        // The LUN was exported behind the derived IQN, backed by the ZVOL device.
        let luns = targets.exported_luns(&handle.iqn).await;
        assert_eq!(luns, vec![handle.device_path.clone()]);

        // The iscsi:// URI is shaped exactly as the compute execute_vm path expects.
        assert!(handle.iscsi_uri.starts_with("iscsi://"));
        let stripped = handle.iscsi_uri.strip_prefix("iscsi://").unwrap();
        let (portal, iqn) = stripped.split_once('/').unwrap();
        assert_eq!(portal, "10.0.11.9:3260");
        assert_eq!(iqn, handle.iqn);
    }

    #[tokio::test]
    async fn deprovision_removes_target_and_destroys_zvol() {
        let zvols = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
        let targets = Arc::new(MockIscsiTargetManager::new());
        let node = StorageNode::new(zvols, targets.clone(), config());

        let handle = node.provision_volume("vm-abc", 8192).await.unwrap();
        assert_eq!(targets.target_count().await, 1);

        node.deprovision_volume("vm-abc").await.unwrap();
        assert_eq!(targets.target_count().await, 0);
        assert!(targets.exported_luns(&handle.iqn).await.is_empty());
    }

    #[tokio::test]
    async fn provision_rolls_back_zvol_if_export_fails() {
        // A target manager that always fails to export.
        struct FailingTargets;
        #[async_trait::async_trait]
        impl IscsiTargetManager for FailingTargets {
            async fn create_target(&self, _iqn: &str) -> io::Result<()> {
                Ok(())
            }
            async fn export_lun(&self, _iqn: &str, _dev: &str) -> io::Result<u32> {
                Err(io::Error::other("export failed"))
            }
            async fn delete_target(&self, _iqn: &str) -> io::Result<()> {
                Ok(())
            }
        }

        let zvols = Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap());
        let node = StorageNode::new(zvols.clone(), Arc::new(FailingTargets), config());

        assert!(node.provision_volume("vm-abc", 8192).await.is_err());
        // The ZVOL must have been rolled back: snapshotting a non-existent ZVOL
        // fails, proving the failed export didn't orphan storage.
        assert!(
            zvols.create_snapshot("vm-abc", "s").await.is_err(),
            "ZVOL should have been rolled back after export failure"
        );
    }

    #[test]
    fn iqn_sanitises_volume_names() {
        let node = StorageNode::new(
            Arc::new(MockZvolManager::try_new("tank".to_string()).unwrap()),
            Arc::new(MockIscsiTargetManager::new()),
            config(),
        );
        assert_eq!(
            node.iqn_for("Tenant_A/Disk 1"),
            "iqn.2025-01.io.microscaler:tenant-a-disk-1"
        );
    }
}
