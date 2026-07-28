//! Per-workload qcow2 overlays over immutable image bundles.

use std::path::{Component, Path, PathBuf};

use crate::hypervisor::qemu::QemuDiskFormat;

use super::KvmImageError;

pub(super) fn validate_workload_id(workload_uuid: &str) -> Result<(), KvmImageError> {
    let path = Path::new(workload_uuid);
    let valid = !workload_uuid.is_empty()
        && workload_uuid.len() <= 128
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
        && workload_uuid
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "-_.".contains(character))
        && workload_uuid != "."
        && workload_uuid != "..";
    if valid {
        Ok(())
    } else {
        Err(KvmImageError::Invalid(
            "workload UUID is not a safe host path component".to_string(),
        ))
    }
}

pub(super) async fn create_overlay(
    qemu_img_bin: &Path,
    workloads_dir: &Path,
    workload_uuid: &str,
    base_disk: &Path,
    base_format: QemuDiskFormat,
) -> Result<PathBuf, KvmImageError> {
    validate_workload_id(workload_uuid)?;
    let workload_dir = workloads_dir.join(workload_uuid);
    tokio::fs::create_dir_all(&workload_dir).await?;
    let overlay_path = workload_dir.join("rootfs.qcow2");
    if overlay_path.is_file() {
        return Ok(overlay_path);
    }

    let base_disk = tokio::fs::canonicalize(base_disk).await?;
    let output = tokio::process::Command::new(qemu_img_bin)
        .arg("create")
        .arg("-f")
        .arg("qcow2")
        .arg("-F")
        .arg(base_format.as_str())
        .arg("-b")
        .arg(&base_disk)
        .arg(&overlay_path)
        .output()
        .await?;
    if !output.status.success() {
        let _ = tokio::fs::remove_file(&overlay_path).await;
        return Err(KvmImageError::Overlay(
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ));
    }
    if !overlay_path.is_file() {
        return Err(KvmImageError::Overlay(
            "qemu-img succeeded without creating an overlay".to_string(),
        ));
    }
    Ok(overlay_path)
}

pub(super) async fn remove_overlay(
    overlay_path: &Path,
    workloads_dir: &Path,
) -> Result<(), KvmImageError> {
    let workloads_root = match tokio::fs::canonicalize(workloads_dir).await {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let parent = overlay_path.parent().ok_or_else(|| {
        KvmImageError::Invalid("owned disk does not have a parent directory".to_string())
    })?;
    let resolved_parent = tokio::fs::canonicalize(parent).await?;
    if !resolved_parent.starts_with(&workloads_root)
        || overlay_path
            .file_name()
            .is_none_or(|name| name != "rootfs.qcow2")
    {
        return Err(KvmImageError::Invalid(
            "refusing to remove a disk outside the Aether workload root".to_string(),
        ));
    }
    match tokio::fs::remove_file(overlay_path).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let mut entries = tokio::fs::read_dir(&resolved_parent).await?;
    if entries.next_entry().await?.is_none() {
        tokio::fs::remove_dir(&resolved_parent).await?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn creates_and_removes_overlay_with_explicit_tool() {
        let directory = tempfile::tempdir().unwrap();
        let base = directory.path().join("base.qcow2");
        std::fs::write(&base, b"base").unwrap();
        let fake_qemu_img = directory.path().join("qemu-img");
        std::fs::write(
            &fake_qemu_img,
            "#!/bin/sh\nfor last do :; done\nprintf overlay > \"$last\"\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&fake_qemu_img).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_qemu_img, permissions).unwrap();
        let workloads = directory.path().join("workloads");

        let overlay = create_overlay(
            &fake_qemu_img,
            &workloads,
            "workload-1",
            &base,
            QemuDiskFormat::Qcow2,
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&overlay).unwrap(), b"overlay");

        remove_overlay(&overlay, &workloads).await.unwrap();
        assert!(!overlay.exists());
    }

    #[test]
    fn rejects_path_like_workload_ids() {
        assert!(validate_workload_id("../../blade").is_err());
        assert!(validate_workload_id("workload/one").is_err());
        assert!(validate_workload_id("workload-1").is_ok());
    }
}
