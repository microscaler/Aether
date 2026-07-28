//! Native KVM guest-image preparation.
//!
//! Aether consumes immutable VM image bundles built from Dockerfiles. OCI is
//! only the distribution format: `aetherd` extracts the bundle, creates a
//! per-workload qcow2 overlay, and boots it directly with QEMU/KVM.

mod contract;
mod oci;
mod overlay;

use async_trait::async_trait;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

pub use contract::{KvmImageManifest, ResolvedKvmBundle};

use crate::hypervisor::qemu::QemuDiskFormat;

/// Explicit runtime class for Aether's native QEMU/KVM implementation.
pub const NATIVE_KVM_RUNTIME_CLASS: &str = "aether-kvm";

/// A disk and direct-boot assets prepared for one workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedKvmImage {
    /// Per-workload or externally owned root disk.
    pub disk_path: PathBuf,
    /// QEMU disk format.
    pub disk_format: QemuDiskFormat,
    /// Optional direct-boot Linux kernel.
    pub kernel_path: Option<PathBuf>,
    /// Optional direct-boot initramfs.
    pub initrd_path: Option<PathBuf>,
    /// Optional kernel command line.
    pub kernel_args: Option<String>,
    /// Disk owned by Aether and removable after teardown.
    pub owned_disk_path: Option<PathBuf>,
}

/// Failures while resolving or preparing a native KVM image.
#[derive(Debug, thiserror::Error)]
pub enum KvmImageError {
    /// The image reference or bundle contract is invalid.
    #[error("invalid KVM image: {0}")]
    Invalid(String),
    /// Registry distribution failed.
    #[error("OCI image pull failed: {0}")]
    Oci(String),
    /// A host filesystem operation failed.
    #[error("KVM image filesystem operation failed: {0}")]
    Io(#[from] std::io::Error),
    /// Per-workload qcow2 creation failed.
    #[error("KVM overlay creation failed: {0}")]
    Overlay(String),
}

/// Image preparation boundary used by the node lifecycle.
#[async_trait]
pub trait KvmImageResolver: Send + Sync {
    /// Resolve an image URI and create any workload-owned disk layer.
    async fn prepare(
        &self,
        image_uri: &str,
        workload_uuid: &str,
    ) -> Result<PreparedKvmImage, KvmImageError>;

    /// Remove a workload-owned disk after the VM has stopped.
    async fn cleanup(&self, owned_disk_path: &Path) -> Result<(), KvmImageError>;
}

/// Default OCI/file image resolver used by `aetherd`.
pub struct KvmImageManager {
    cache_dir: PathBuf,
    workloads_dir: PathBuf,
    qemu_img_bin: PathBuf,
    materialize_lock: Mutex<()>,
}

impl KvmImageManager {
    /// Create a resolver with explicit host paths.
    #[must_use]
    pub fn new(cache_dir: impl Into<PathBuf>, workloads_dir: impl Into<PathBuf>) -> Self {
        Self {
            cache_dir: cache_dir.into(),
            workloads_dir: workloads_dir.into(),
            qemu_img_bin: PathBuf::from("/usr/bin/qemu-img"),
            materialize_lock: Mutex::new(()),
        }
    }

    /// Construct from the node's non-secret environment configuration.
    #[must_use]
    pub fn from_environment() -> Self {
        let cache_dir = std::env::var_os("AETHER_IMAGE_CACHE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/aether/images"));
        let workloads_dir = std::env::var_os("AETHER_WORKLOADS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/aether/workloads"));
        let mut manager = Self::new(cache_dir, workloads_dir);
        if let Some(binary) = std::env::var_os("AETHER_QEMU_IMG_BIN") {
            manager.qemu_img_bin = PathBuf::from(binary);
        }
        manager
    }

    /// Override `qemu-img`, primarily for hermetic tests.
    #[must_use]
    pub fn with_qemu_img_bin(mut self, binary: impl Into<PathBuf>) -> Self {
        self.qemu_img_bin = binary.into();
        self
    }

    async fn prepare_bundle(
        &self,
        bundle_dir: &Path,
        workload_uuid: &str,
    ) -> Result<PreparedKvmImage, KvmImageError> {
        let bundle = contract::load_bundle(bundle_dir)?;
        let overlay = overlay::create_overlay(
            &self.qemu_img_bin,
            &self.workloads_dir,
            workload_uuid,
            &bundle.disk_path,
            bundle.disk_format,
        )
        .await?;
        Ok(PreparedKvmImage {
            disk_path: overlay.clone(),
            disk_format: QemuDiskFormat::Qcow2,
            kernel_path: Some(bundle.kernel_path),
            initrd_path: Some(bundle.initrd_path),
            kernel_args: Some(bundle.kernel_args),
            owned_disk_path: Some(overlay),
        })
    }
}

#[async_trait]
impl KvmImageResolver for KvmImageManager {
    async fn prepare(
        &self,
        image_uri: &str,
        workload_uuid: &str,
    ) -> Result<PreparedKvmImage, KvmImageError> {
        overlay::validate_workload_id(workload_uuid)?;

        if let Some(reference) = image_uri.strip_prefix("oci://") {
            let _guard = self.materialize_lock.lock().await;
            let bundle_dir = oci::materialize_bundle(reference, &self.cache_dir).await?;
            return self.prepare_bundle(&bundle_dir, workload_uuid).await;
        }

        if image_uri.starts_with("file://") {
            let url = url::Url::parse(image_uri)
                .map_err(|error| KvmImageError::Invalid(error.to_string()))?;
            let path = url.to_file_path().map_err(|()| {
                KvmImageError::Invalid("file image URI is not a local path".to_string())
            })?;
            let bundle_dir = if path.is_dir() {
                path
            } else if path.file_name().is_some_and(|name| name == "image.json") {
                path.parent()
                    .ok_or_else(|| {
                        KvmImageError::Invalid("image manifest has no parent".to_string())
                    })?
                    .to_path_buf()
            } else {
                return Ok(legacy_disk(path));
            };
            return self.prepare_bundle(&bundle_dir, workload_uuid).await;
        }

        Ok(legacy_disk(PathBuf::from(image_uri)))
    }

    async fn cleanup(&self, owned_disk_path: &Path) -> Result<(), KvmImageError> {
        overlay::remove_overlay(owned_disk_path, &self.workloads_dir).await
    }
}

fn legacy_disk(path: PathBuf) -> PreparedKvmImage {
    let disk_format = if path
        .extension()
        .is_some_and(|extension| extension == "qcow2")
    {
        QemuDiskFormat::Qcow2
    } else {
        QemuDiskFormat::Raw
    };
    PreparedKvmImage {
        disk_path: path,
        disk_format,
        kernel_path: None,
        initrd_path: None,
        kernel_args: None,
        owned_disk_path: None,
    }
}

/// Whether a northbound runtime class selects Aether's native KVM path.
#[must_use]
pub fn is_native_kvm_runtime(runtime_class: &str) -> bool {
    runtime_class.is_empty() || runtime_class == NATIVE_KVM_RUNTIME_CLASS
}

/// Validate a workload identifier before using it in host paths or sockets.
pub fn validate_workload_id(workload_uuid: &str) -> Result<(), KvmImageError> {
    overlay::validate_workload_id(workload_uuid)
}
