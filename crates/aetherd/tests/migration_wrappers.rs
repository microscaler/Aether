// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Tests for the thin live-migration QMP wrappers.
//!
//! `ConvergenceManager`, `BlockReplicator`, and `MemoryMigrator` each delegate to
//! `QmpClient` over the VM's QMP socket. These were previously untested. Here a
//! mock QMP server (which can serve several sequential connections — one per QMP
//! call the wrapper makes) verifies both the commands put on the wire and the
//! wrappers' control flow: multi-step sequences, the completion poll loop, and
//! error short-circuiting.

use aetherd::migration::block::BlockReplicator;
use aetherd::migration::converge::ConvergenceManager;
use aetherd::migration::memory::MemoryMigrator;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const GREETING: &[u8] =
    b"{\"QMP\": {\"version\": {\"qemu\": {\"major\": 9, \"minor\": 0, \"micro\": 0}}, \"capabilities\": []}}\n";
const CAPS_OK: &str = "{\"return\": {}}\n";

/// Serve exactly `responses.len()` sequential QMP connections. For each: send the
/// greeting, ack the capabilities handshake, read the client's command (captured
/// and returned), and answer it with the matching entry from `responses`.
///
/// The number of responses MUST equal the number of QMP calls the wrapper under
/// test makes, otherwise the final `accept()` would block.
async fn mock_qmp_server(listener: UnixListener, responses: Vec<&'static str>) -> Vec<String> {
    let mut captured = Vec::new();
    for resp in responses {
        let (stream, _) = match listener.accept().await {
            Ok(pair) => pair,
            Err(_) => break,
        };
        let (read_half, mut write_half) = stream.into_split();
        let mut reader = tokio::io::BufReader::new(read_half);

        if write_half.write_all(GREETING).await.is_err() {
            break;
        }
        let mut caps = String::new();
        let _ = reader.read_line(&mut caps).await;
        if write_half.write_all(CAPS_OK.as_bytes()).await.is_err() {
            break;
        }
        let mut cmd = String::new();
        let _ = reader.read_line(&mut cmd).await;
        let _ = write_half.write_all(resp.as_bytes()).await;
        captured.push(cmd);
    }
    captured
}

fn bind_socket(dir: &tempfile::TempDir, name: &str) -> std::io::Result<(String, UnixListener)> {
    let path = dir.path().join(name).to_string_lossy().into_owned();
    let listener = UnixListener::bind(&path)?;
    Ok((path, listener))
}

// --------------------------------------------------------------------------
// ConvergenceManager
// --------------------------------------------------------------------------

#[tokio::test]
async fn convergence_enable_sets_auto_converge_true() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "c.sock")?;
    let server = tokio::spawn(mock_qmp_server(listener, vec![CAPS_OK]));

    ConvergenceManager::new(path).enable_auto_converge().await?;

    let cmds = server.await?;
    let cmd = cmds.first().ok_or("no command captured")?;
    assert!(cmd.contains("migrate-set-capabilities"), "cmd was: {cmd}");
    assert!(cmd.contains("auto-converge"), "cmd was: {cmd}");
    assert!(cmd.contains("true"), "cmd was: {cmd}");
    Ok(())
}

#[tokio::test]
async fn convergence_disable_sets_auto_converge_false() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "c.sock")?;
    let server = tokio::spawn(mock_qmp_server(listener, vec![CAPS_OK]));

    ConvergenceManager::new(path)
        .disable_auto_converge()
        .await?;

    let cmds = server.await?;
    let cmd = cmds.first().ok_or("no command captured")?;
    assert!(cmd.contains("auto-converge"), "cmd was: {cmd}");
    assert!(cmd.contains("false"), "cmd was: {cmd}");
    Ok(())
}

// --------------------------------------------------------------------------
// BlockReplicator
// --------------------------------------------------------------------------

#[tokio::test]
async fn block_prepare_destination_starts_then_adds_nbd() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "b.sock")?;
    // Two QMP calls: nbd-server-start, then nbd-server-add.
    let server = tokio::spawn(mock_qmp_server(listener, vec![CAPS_OK, CAPS_OK]));

    BlockReplicator::new(path)
        .prepare_destination("drive-root", "10.0.0.9:10809")
        .await?;

    let cmds = server.await?;
    assert_eq!(cmds.len(), 2, "expected two QMP calls, got {}", cmds.len());
    assert!(
        cmds[0].contains("nbd-server-start"),
        "cmd0 was: {}",
        cmds[0]
    );
    assert!(
        cmds[0].contains("\"host\":\"10.0.0.9\""),
        "cmd0 was: {}",
        cmds[0]
    );
    assert!(
        cmds[0].contains("\"port\":\"10809\""),
        "cmd0 was: {}",
        cmds[0]
    );
    assert!(cmds[1].contains("nbd-server-add"), "cmd1 was: {}", cmds[1]);
    assert!(cmds[1].contains("drive-root"), "cmd1 was: {}", cmds[1]);
    Ok(())
}

#[tokio::test]
async fn block_prepare_destination_short_circuits_on_error() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "b.sock")?;
    // Only ONE response: the first call (nbd-server-start) errors, so the wrapper
    // must return before ever calling nbd-server-add (no second connection).
    let server = tokio::spawn(mock_qmp_server(
        listener,
        vec!["{\"error\": {\"class\": \"GenericError\", \"desc\": \"nope\"}}\n"],
    ));

    let result = BlockReplicator::new(path)
        .prepare_destination("drive-root", "10.0.0.9:10809")
        .await;
    assert!(result.is_err(), "expected prepare_destination to fail");

    let cmds = server.await?;
    assert_eq!(cmds.len(), 1, "add must not be called after start fails");
    Ok(())
}

#[tokio::test]
async fn block_start_mirroring_issues_drive_mirror() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "b.sock")?;
    let server = tokio::spawn(mock_qmp_server(listener, vec![CAPS_OK]));

    BlockReplicator::new(path)
        .start_mirroring("drive-root", "nbd:10.0.0.9:10809")
        .await?;

    let cmds = server.await?;
    let cmd = cmds.first().ok_or("no command captured")?;
    assert!(cmd.contains("drive-mirror"), "cmd was: {cmd}");
    assert!(cmd.contains("drive-root"), "cmd was: {cmd}");
    assert!(cmd.contains("nbd:10.0.0.9:10809"), "cmd was: {cmd}");
    Ok(())
}

// --------------------------------------------------------------------------
// MemoryMigrator
// --------------------------------------------------------------------------

#[tokio::test]
async fn memory_start_migration_sends_uri() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "m.sock")?;
    let server = tokio::spawn(mock_qmp_server(listener, vec![CAPS_OK]));

    MemoryMigrator::new(path)
        .start_migration("tcp:10.0.0.9:4444")
        .await?;

    let cmds = server.await?;
    let cmd = cmds.first().ok_or("no command captured")?;
    assert!(cmd.contains("\"execute\":\"migrate\""), "cmd was: {cmd}");
    assert!(cmd.contains("tcp:10.0.0.9:4444"), "cmd was: {cmd}");
    Ok(())
}

#[tokio::test]
async fn memory_wait_for_completion_returns_ok_when_completed() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "m.sock")?;
    let server = tokio::spawn(mock_qmp_server(
        listener,
        vec!["{\"return\": {\"status\": \"completed\"}}\n"],
    ));

    MemoryMigrator::new(path).wait_for_completion().await?;
    let _ = server.await;
    Ok(())
}

#[tokio::test]
async fn memory_wait_for_completion_polls_until_completed() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "m.sock")?;
    // First poll reports "active" (keep polling), second reports "completed".
    let server = tokio::spawn(mock_qmp_server(
        listener,
        vec![
            "{\"return\": {\"status\": \"active\"}}\n",
            "{\"return\": {\"status\": \"completed\"}}\n",
        ],
    ));

    MemoryMigrator::new(path).wait_for_completion().await?;

    let cmds = server.await?;
    assert_eq!(cmds.len(), 2, "expected two poll iterations");
    assert!(cmds[0].contains("query-migrate"), "cmd0 was: {}", cmds[0]);
    Ok(())
}

#[tokio::test]
async fn memory_wait_for_completion_errors_when_failed() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "m.sock")?;
    let server = tokio::spawn(mock_qmp_server(
        listener,
        vec!["{\"return\": {\"status\": \"failed\"}}\n"],
    ));

    let result = MemoryMigrator::new(path).wait_for_completion().await;
    assert!(
        result.is_err(),
        "expected failed migration to surface as Err"
    );
    let _ = server.await;
    Ok(())
}
