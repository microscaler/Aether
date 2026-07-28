//! Optional local-registry smoke for the native KVM OCI contract.

#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

use aetherd::image::{KvmImageManager, KvmImageResolver};
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
#[ignore = "requires AETHER_TEST_KVM_IMAGE_URI and a reachable OCI registry"]
async fn pulls_docker_built_bundle_and_creates_overlay() -> Result<(), Box<dyn std::error::Error>> {
    let image_uri = std::env::var("AETHER_TEST_KVM_IMAGE_URI")?;
    let directory = tempfile::tempdir()?;
    let fake_qemu_img = directory.path().join("qemu-img");
    std::fs::write(
        &fake_qemu_img,
        "#!/bin/sh\nfor last do :; done\nprintf overlay > \"$last\"\n",
    )?;
    let mut permissions = std::fs::metadata(&fake_qemu_img)?.permissions();
    permissions.set_mode(0o755);
    std::fs::set_permissions(&fake_qemu_img, permissions)?;

    let manager = KvmImageManager::new(
        directory.path().join("cache"),
        directory.path().join("workloads"),
    )
    .with_qemu_img_bin(fake_qemu_img);
    let prepared = manager.prepare(&image_uri, "oci-smoke-1").await?;

    assert_eq!(std::fs::read(&prepared.disk_path)?, b"overlay");
    assert!(prepared
        .kernel_path
        .as_deref()
        .is_some_and(std::path::Path::is_file));
    assert!(prepared
        .initrd_path
        .as_deref()
        .is_some_and(std::path::Path::is_file));
    assert_eq!(
        prepared.kernel_args.as_deref(),
        Some("root=/dev/vda rw rootfstype=ext4 console=ttyS0,115200n8 panic=1")
    );

    let owned_disk = prepared
        .owned_disk_path
        .as_deref()
        .ok_or("OCI bundle did not create a workload-owned overlay")?;
    manager.cleanup(owned_disk).await?;
    assert!(!owned_disk.exists());
    Ok(())
}
