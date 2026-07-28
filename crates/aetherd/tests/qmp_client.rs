// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Direct tests for the QEMU Machine Protocol (QMP) client.
//!
//! The QMP command methods (`migrate`, `drive_mirror`, `nbd_server_*`,
//! `set_migration_capability`, `query_status`, `query_migrate`) previously had
//! no direct coverage — they were only exercised transitively by the mock-QMP
//! lifecycle test. This suite stands up a mock QMP server on a Unix socket and,
//! for each method, verifies:
//!   * the response handling (status mapping, success vs. `error` replies), and
//!   * the exact command JSON the client puts on the wire.
//!
//! Every `QmpClient` method opens a fresh connection and performs the
//! `greeting -> qmp_capabilities -> command` handshake, so the mock handles a
//! single connection per call.

use aetherd::hypervisor::qemu::QmpClient;
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
use tokio::net::UnixListener;

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A minimal QMP server greeting (one line, as real QEMU sends on connect).
const GREETING: &[u8] =
    b"{\"QMP\": {\"version\": {\"qemu\": {\"major\": 9, \"minor\": 0, \"micro\": 0}}, \"capabilities\": []}}\n";

/// Handle exactly one QMP connection: send the greeting, acknowledge the
/// capabilities handshake with `caps_response`, then read the client's command
/// (returned to the caller) and answer it with `cmd_response`.
async fn mock_qmp(
    listener: UnixListener,
    caps_response: &'static str,
    cmd_response: &'static str,
) -> Option<String> {
    let (stream, _) = listener.accept().await.ok()?;
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = tokio::io::BufReader::new(read_half);

    write_half.write_all(GREETING).await.ok()?;

    let mut caps = String::new();
    reader.read_line(&mut caps).await.ok()?;
    write_half.write_all(caps_response.as_bytes()).await.ok()?;

    let mut cmd = String::new();
    reader.read_line(&mut cmd).await.ok()?;
    write_half.write_all(cmd_response.as_bytes()).await.ok()?;

    Some(cmd)
}

/// A capabilities reply that accepts the handshake.
const CAPS_OK: &str = "{\"return\": {}}\n";

/// Bind a fresh QMP socket inside `dir` and return (path, listener).
fn bind_socket(dir: &tempfile::TempDir, name: &str) -> std::io::Result<(String, UnixListener)> {
    let path = dir.path().join(name).to_string_lossy().into_owned();
    let listener = UnixListener::bind(&path)?;
    Ok((path, listener))
}

// --------------------------------------------------------------------------
// query-status mapping
// --------------------------------------------------------------------------

#[tokio::test]
async fn query_status_maps_running() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(
        listener,
        CAPS_OK,
        "{\"return\": {\"status\": \"running\"}}\n",
    ));

    let status = QmpClient::new(path).query_status().await?;
    assert_eq!(status, "RUNNING");

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("query-status"), "cmd was: {cmd}");
    Ok(())
}

#[tokio::test]
async fn query_status_maps_paused() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(
        listener,
        CAPS_OK,
        "{\"return\": {\"status\": \"paused\"}}\n",
    ));

    assert_eq!(QmpClient::new(path).query_status().await?, "PAUSED");
    let _ = server.await;
    Ok(())
}

#[tokio::test]
async fn query_status_unknown_state_maps_stopped() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(
        listener,
        CAPS_OK,
        "{\"return\": {\"status\": \"prelaunch\"}}\n",
    ));

    assert_eq!(QmpClient::new(path).query_status().await?, "STOPPED");
    let _ = server.await;
    Ok(())
}

#[tokio::test]
async fn query_status_missing_field_defaults_stopped() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    // No "status" field in the return object.
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    assert_eq!(QmpClient::new(path).query_status().await?, "STOPPED");
    let _ = server.await;
    Ok(())
}

// --------------------------------------------------------------------------
// migrate
// --------------------------------------------------------------------------

#[tokio::test]
async fn migrate_sends_uri_and_succeeds() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    QmpClient::new(path).migrate("tcp:10.0.0.5:4444").await?;

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("\"execute\":\"migrate\""), "cmd was: {cmd}");
    assert!(cmd.contains("tcp:10.0.0.5:4444"), "cmd was: {cmd}");
    Ok(())
}

#[tokio::test]
async fn migrate_surfaces_qmp_error() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(
        listener,
        CAPS_OK,
        "{\"error\": {\"class\": \"GenericError\", \"desc\": \"boom\"}}\n",
    ));

    let result = QmpClient::new(path).migrate("tcp:10.0.0.5:4444").await;
    assert!(result.is_err(), "expected migrate to surface the QMP error");
    let _ = server.await;
    Ok(())
}

// --------------------------------------------------------------------------
// migration capabilities & parameters
// --------------------------------------------------------------------------

#[tokio::test]
async fn set_migration_capability_builds_command() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    QmpClient::new(path)
        .set_migration_capability("auto-converge", true)
        .await?;

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("migrate-set-capabilities"), "cmd was: {cmd}");
    assert!(cmd.contains("auto-converge"), "cmd was: {cmd}");
    assert!(cmd.contains("true"), "cmd was: {cmd}");
    Ok(())
}

// --------------------------------------------------------------------------
// NBD server (IPv4 / IPv6 address parsing)
// --------------------------------------------------------------------------

#[tokio::test]
async fn nbd_server_start_parses_ipv4_host_and_port() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    QmpClient::new(path)
        .nbd_server_start("127.0.0.1:10809")
        .await?;

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("nbd-server-start"), "cmd was: {cmd}");
    assert!(cmd.contains("\"host\":\"127.0.0.1\""), "cmd was: {cmd}");
    assert!(cmd.contains("\"port\":\"10809\""), "cmd was: {cmd}");
    Ok(())
}

#[tokio::test]
async fn nbd_server_start_parses_ipv6_host_and_port() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    QmpClient::new(path).nbd_server_start("[::1]:10809").await?;

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("\"host\":\"::1\""), "cmd was: {cmd}");
    assert!(cmd.contains("\"port\":\"10809\""), "cmd was: {cmd}");
    Ok(())
}

#[tokio::test]
async fn nbd_server_add_marks_device_writable() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    QmpClient::new(path).nbd_server_add("drive-root").await?;

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("nbd-server-add"), "cmd was: {cmd}");
    assert!(cmd.contains("drive-root"), "cmd was: {cmd}");
    assert!(cmd.contains("\"writable\":true"), "cmd was: {cmd}");
    Ok(())
}

// --------------------------------------------------------------------------
// drive-mirror
// --------------------------------------------------------------------------

#[tokio::test]
async fn drive_mirror_uses_full_sync_existing_mode() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(listener, CAPS_OK, "{\"return\": {}}\n"));

    QmpClient::new(path)
        .drive_mirror("drive-root", "nbd:10.0.0.5:10809")
        .await?;

    let cmd = server.await?.ok_or("no command captured")?;
    assert!(cmd.contains("drive-mirror"), "cmd was: {cmd}");
    assert!(cmd.contains("drive-root"), "cmd was: {cmd}");
    assert!(cmd.contains("nbd:10.0.0.5:10809"), "cmd was: {cmd}");
    assert!(cmd.contains("\"sync\":\"full\""), "cmd was: {cmd}");
    assert!(cmd.contains("\"mode\":\"existing\""), "cmd was: {cmd}");
    Ok(())
}

// --------------------------------------------------------------------------
// query-migrate returns the raw response
// --------------------------------------------------------------------------

#[tokio::test]
async fn query_migrate_returns_raw_response() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    let server = tokio::spawn(mock_qmp(
        listener,
        CAPS_OK,
        "{\"return\": {\"status\": \"active\"}}\n",
    ));

    let raw = QmpClient::new(path).query_migrate().await?;
    assert!(raw.contains("active"), "raw was: {raw}");
    let _ = server.await;
    Ok(())
}

// --------------------------------------------------------------------------
// capability negotiation failure
// --------------------------------------------------------------------------

#[tokio::test]
async fn negotiation_failure_is_surfaced() -> TestResult {
    let dir = tempdir()?;
    let (path, listener) = bind_socket(&dir, "s.sock")?;
    // The capabilities handshake is answered with an error (no "return"), so the
    // client must fail before sending any command.
    let server = tokio::spawn(mock_qmp(
        listener,
        "{\"error\": {\"class\": \"CommandNotFound\"}}\n",
        "{\"return\": {}}\n",
    ));

    let result = QmpClient::new(path).query_status().await;
    assert!(result.is_err(), "expected negotiation failure to surface");
    let _ = server.await;
    Ok(())
}
