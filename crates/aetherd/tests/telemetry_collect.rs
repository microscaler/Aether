// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! End-to-end tests for `TelemetryCollector::collect`.
//!
//! `collect()` reads four host sources through configurable paths and falls back
//! to fixed mock values when a source can't be read. Unit tests already cover the
//! individual parsers; these tests drive the whole `collect()` path two ways:
//!   1. against on-disk fixtures that mimic `/proc/loadavg`, `/proc/meminfo`, and
//!      the NVMe hwmon `temp*_input` sysfs node, and
//!   2. with missing sources, asserting the documented fallback values.
//!
//! All fixtures are written under a unique temp directory per test so the suite
//! is safe under nextest's parallel execution.

use aetherd::telemetry::{TelemetryCollector, TelemetryConfig};
use std::path::PathBuf;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const GIB: u64 = 1024 * 1024 * 1024;

/// Create a unique, empty temp directory for a test's fixtures.
fn unique_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "aether-telemetry-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

#[test]
fn collect_parses_configured_fixture_files() -> TestResult {
    let dir = unique_dir("parse")?;

    let loadavg = dir.join("loadavg");
    let meminfo = dir.join("meminfo");
    let nvme = dir.join("temp1_input");

    // Mirror the real kernel formats.
    std::fs::write(&loadavg, "0.15 0.25 0.35 1/512 12345\n")?;
    std::fs::write(
        &meminfo,
        "MemTotal:       16384 kB\nMemAvailable:    8192 kB\nMemFree:         4096 kB\n",
    )?;
    std::fs::write(&nvme, "45000\n")?; // hwmon reports milli-degrees C

    let config = TelemetryConfig {
        loadavg_path: loadavg.to_string_lossy().into_owned(),
        meminfo_path: meminfo.to_string_lossy().into_owned(),
        nvme_temp_path: nvme.to_string_lossy().into_owned(),
        mount_point: "/".to_string(), // real statvfs; values are machine-dependent
    };

    let metrics = TelemetryCollector::new(config).collect(3);

    // Load averages parse exactly (f64 of "0.15" equals the 0.15 literal).
    assert_eq!(metrics.load_one, 0.15);
    assert_eq!(metrics.load_five, 0.25);
    assert_eq!(metrics.load_fifteen, 0.35);

    // meminfo values are kB * 1024.
    assert_eq!(metrics.mem_total, 16384 * 1024);
    assert_eq!(metrics.mem_available, 8192 * 1024);

    // NVMe temperature is milli-degrees / 1000.
    assert!(
        (44.9..=45.1).contains(&metrics.nvme_temp),
        "expected ~45.0 C, got {}",
        metrics.nvme_temp
    );

    // Real root filesystem: sanity, not exact values.
    assert!(metrics.disk_total > 0);
    assert!(metrics.disk_available <= metrics.disk_total);

    // available_parallelism is always at least one core.
    assert!(metrics.cpu_cores >= 1);

    // active_migrations is passed straight through.
    assert_eq!(metrics.active_migrations, 3);

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

#[test]
fn collect_falls_back_when_sources_missing() -> TestResult {
    let dir = unique_dir("fallback")?;

    // A valid NVMe fixture keeps that source deterministic (so the parser does not
    // fall through to the `nvme smart-log` shell path, whose result depends on the
    // host); loadavg/meminfo/mount point are intentionally absent.
    let nvme = dir.join("temp1_input");
    std::fs::write(&nvme, "30000\n")?;

    let config = TelemetryConfig {
        loadavg_path: dir
            .join("does-not-exist-loadavg")
            .to_string_lossy()
            .into_owned(),
        meminfo_path: dir
            .join("does-not-exist-meminfo")
            .to_string_lossy()
            .into_owned(),
        nvme_temp_path: nvme.to_string_lossy().into_owned(),
        mount_point: dir.join("no-such-mount").to_string_lossy().into_owned(),
    };

    let metrics = TelemetryCollector::new(config).collect(0);

    // Documented loadavg fallback: 0.5 across the board.
    assert_eq!(metrics.load_one, 0.5);
    assert_eq!(metrics.load_five, 0.5);
    assert_eq!(metrics.load_fifteen, 0.5);

    // Documented meminfo fallback: 16 GiB total / 8 GiB available.
    assert_eq!(metrics.mem_total, 16 * GIB);
    assert_eq!(metrics.mem_available, 8 * GIB);

    // Documented disk fallback: 100 GiB total / 50 GiB available.
    assert_eq!(metrics.disk_total, 100 * GIB);
    assert_eq!(metrics.disk_available, 50 * GIB);

    // NVMe still parses from the valid fixture (no shell fallback).
    assert!(
        (29.9..=30.1).contains(&metrics.nvme_temp),
        "expected ~30.0 C, got {}",
        metrics.nvme_temp
    );

    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}
