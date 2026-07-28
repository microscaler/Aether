// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Lifecycle tests for `MockZvolManager`.
//!
//! The mock ZVOL manager simulates local ZFS volumes with sparse files so the
//! rest of the daemon can be exercised without a real ZFS pool. It previously
//! had no tests; this suite pins the create/snapshot/clone/rollback/resize/
//! destroy contract every consumer of the `ZvolManager` trait relies on,
//! including the not-found error paths.

use aetherd::storage::zfs::MockZvolManager;
use aetherd::storage::ZvolManager;
use std::path::Path;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn manager() -> std::io::Result<MockZvolManager> {
    MockZvolManager::try_new("tank".to_string())
}

#[tokio::test]
async fn create_zvol_writes_backing_file_of_requested_size() -> TestResult {
    let mgr = manager()?;
    let path = mgr.create_zvol("vol1", 8192).await?;

    assert!(Path::new(&path).exists(), "backing file should exist");
    let meta = std::fs::metadata(&path)?;
    assert_eq!(
        meta.len(),
        8192,
        "sparse file should have the requested length"
    );
    Ok(())
}

#[tokio::test]
async fn snapshot_then_clone_produces_a_new_volume() -> TestResult {
    let mgr = manager()?;
    mgr.create_zvol("db", 4096).await?;
    mgr.create_snapshot("db", "base").await?;

    // clone_zvol takes the fully-qualified "<zvol>@<snapshot>" key.
    let clone_path = mgr.clone_zvol("db@base", "db-clone").await?;
    assert!(Path::new(&clone_path).exists());
    let meta = std::fs::metadata(&clone_path)?;
    assert_eq!(meta.len(), 4096, "clone inherits the origin size");
    Ok(())
}

#[tokio::test]
async fn snapshot_of_missing_zvol_is_not_found() -> TestResult {
    let mgr = manager()?;
    assert!(mgr.create_snapshot("ghost", "s1").await.is_err());
    Ok(())
}

#[tokio::test]
async fn clone_of_missing_snapshot_is_not_found() -> TestResult {
    let mgr = manager()?;
    assert!(mgr.clone_zvol("nope@nope", "c1").await.is_err());
    Ok(())
}

#[tokio::test]
async fn resize_updates_existing_and_rejects_missing() -> TestResult {
    let mgr = manager()?;
    let path = mgr.create_zvol("vol", 1024).await?;
    assert_eq!(std::fs::metadata(&path)?.len(), 1024);

    // resize_zvol updates the same backing file in place.
    mgr.resize_zvol("vol", 2048).await?;
    assert_eq!(
        std::fs::metadata(&path)?.len(),
        2048,
        "resize should update the backing file length"
    );

    assert!(
        mgr.resize_zvol("ghost", 4096).await.is_err(),
        "resizing an unknown volume must fail"
    );
    Ok(())
}

#[tokio::test]
async fn rollback_requires_an_existing_snapshot() -> TestResult {
    let mgr = manager()?;
    mgr.create_zvol("vol", 1024).await?;
    mgr.create_snapshot("vol", "s1").await?;

    mgr.rollback_zvol("vol", "s1").await?; // present -> Ok
    assert!(
        mgr.rollback_zvol("vol", "missing").await.is_err(),
        "rollback to an unknown snapshot must fail"
    );
    Ok(())
}

#[tokio::test]
async fn destroy_removes_volume_and_its_snapshots() -> TestResult {
    let mgr = manager()?;
    mgr.create_zvol("vol", 1024).await?;
    mgr.create_snapshot("vol", "s1").await?;

    mgr.destroy_zvol("vol").await?;

    // The volume is gone: snapshotting it again fails...
    assert!(mgr.create_snapshot("vol", "s2").await.is_err());
    // ...and its old snapshot no longer resolves for rollback.
    assert!(mgr.rollback_zvol("vol", "s1").await.is_err());
    Ok(())
}

#[tokio::test]
async fn configure_arc_cache_limit_is_a_noop_success() -> TestResult {
    let mgr = manager()?;
    mgr.configure_arc_cache_limit().await?;
    Ok(())
}
