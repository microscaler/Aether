//! On-disk contract for Docker-built KVM image bundles.

use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};

use crate::hypervisor::qemu::QemuDiskFormat;

use super::KvmImageError;

const IMAGE_MANIFEST: &str = "image.json";

/// Versioned metadata embedded in every Aether KVM OCI image.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KvmImageManifest {
    /// Contract schema. Only version 1 is currently supported.
    pub schema_version: u32,
    /// Guest architecture (`x86_64` for the current KVM implementation).
    pub architecture: String,
    /// Root disk descriptor.
    pub disk: DiskDescriptor,
    /// Direct-boot kernel path inside the bundle.
    pub kernel_path: String,
    /// Direct-boot initramfs path inside the bundle.
    pub initrd_path: String,
    /// Linux root device used in the kernel command line.
    pub root_device: String,
    /// Additional non-secret kernel arguments.
    #[serde(default)]
    pub kernel_args: Vec<String>,
}

/// Root disk metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DiskDescriptor {
    /// Disk file path inside the bundle.
    pub path: String,
    /// On-disk QEMU format.
    pub format: QemuDiskFormat,
}

/// Validated host paths for one immutable bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedKvmBundle {
    /// Immutable base disk.
    pub disk_path: PathBuf,
    /// Base disk format.
    pub disk_format: QemuDiskFormat,
    /// Direct-boot kernel.
    pub kernel_path: PathBuf,
    /// Direct-boot initramfs.
    pub initrd_path: PathBuf,
    /// Complete kernel command line.
    pub kernel_args: String,
}

pub(super) fn load_bundle(bundle_dir: &Path) -> Result<ResolvedKvmBundle, KvmImageError> {
    let bytes = std::fs::read(bundle_dir.join(IMAGE_MANIFEST))?;
    let manifest: KvmImageManifest = serde_json::from_slice(&bytes)
        .map_err(|error| KvmImageError::Invalid(format!("decode image.json: {error}")))?;
    validate_manifest(&manifest)?;

    let disk_path = resolve_file(bundle_dir, &manifest.disk.path)?;
    let kernel_path = resolve_file(bundle_dir, &manifest.kernel_path)?;
    let initrd_path = resolve_file(bundle_dir, &manifest.initrd_path)?;
    let mut args = vec![format!("root={}", manifest.root_device)];
    args.extend(manifest.kernel_args);

    Ok(ResolvedKvmBundle {
        disk_path,
        disk_format: manifest.disk.format,
        kernel_path,
        initrd_path,
        kernel_args: args.join(" "),
    })
}

fn validate_manifest(manifest: &KvmImageManifest) -> Result<(), KvmImageError> {
    if manifest.schema_version != 1 {
        return Err(KvmImageError::Invalid(format!(
            "unsupported image schema {}",
            manifest.schema_version
        )));
    }
    if manifest.architecture != "x86_64" {
        return Err(KvmImageError::Invalid(format!(
            "unsupported image architecture {}",
            manifest.architecture
        )));
    }
    if !manifest.root_device.starts_with("/dev/")
        || manifest.root_device.chars().any(char::is_whitespace)
    {
        return Err(KvmImageError::Invalid("invalid root device".to_string()));
    }
    if manifest.kernel_args.iter().any(|argument| {
        argument.is_empty()
            || argument.starts_with("root=")
            || argument
                .chars()
                .any(|character| matches!(character, '\n' | '\r' | '\0'))
    }) {
        return Err(KvmImageError::Invalid(
            "invalid or duplicate-root kernel argument".to_string(),
        ));
    }
    Ok(())
}

fn resolve_file(bundle_dir: &Path, relative: &str) -> Result<PathBuf, KvmImageError> {
    let relative_path = Path::new(relative);
    if relative_path.as_os_str().is_empty()
        || relative_path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(KvmImageError::Invalid(format!(
            "bundle path must be relative and traversal-free: {relative}"
        )));
    }
    let bundle_root = std::fs::canonicalize(bundle_dir)?;
    let resolved = std::fs::canonicalize(bundle_dir.join(relative_path))?;
    if !resolved.starts_with(&bundle_root) || !resolved.is_file() {
        return Err(KvmImageError::Invalid(format!(
            "bundle file escapes its root: {relative}"
        )));
    }
    Ok(resolved)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn write_bundle(root: &Path, disk_path: &str) {
        std::fs::write(root.join("rootfs.qcow2"), b"disk").unwrap();
        std::fs::write(root.join("vmlinuz"), b"kernel").unwrap();
        std::fs::write(root.join("initrd.img"), b"initrd").unwrap();
        let manifest = KvmImageManifest {
            schema_version: 1,
            architecture: "x86_64".to_string(),
            disk: DiskDescriptor {
                path: disk_path.to_string(),
                format: QemuDiskFormat::Qcow2,
            },
            kernel_path: "vmlinuz".to_string(),
            initrd_path: "initrd.img".to_string(),
            root_device: "/dev/vda".to_string(),
            kernel_args: vec!["rw".to_string(), "console=ttyS0".to_string()],
        };
        std::fs::write(
            root.join(IMAGE_MANIFEST),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn resolves_versioned_bundle() {
        let directory = tempfile::tempdir().unwrap();
        write_bundle(directory.path(), "rootfs.qcow2");
        let bundle = load_bundle(directory.path()).unwrap();
        assert_eq!(bundle.disk_format, QemuDiskFormat::Qcow2);
        assert_eq!(bundle.kernel_args, "root=/dev/vda rw console=ttyS0");
    }

    #[test]
    fn rejects_path_traversal() {
        let directory = tempfile::tempdir().unwrap();
        write_bundle(directory.path(), "../rootfs.qcow2");
        let error = load_bundle(directory.path()).unwrap_err();
        assert!(error.to_string().contains("traversal-free"));
    }
}
