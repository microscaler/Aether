// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Precision tests for the reverse-bid scoring formula.
//!
//! The existing `bidding_resource_thresholds` suite verifies *ranges* and the
//! `-1` rejection boundaries. This suite pins the *exact* score arithmetic that
//! was previously untested:
//!   * the Memory 40% / CPU 40% / Disk 20% weighting,
//!   * the per-migration 15% penalty,
//!   * the 60-80 C temperature gradient, and
//!   * the CPU-load-ratio boundary (equal-to-max is allowed, above-max rejects).
//!
//! Expected values are derived directly from `Bidder::calculate_bid`:
//!   raw   = (mem*0.4 + cpu*0.4 + disk*0.2) * temp_penalty * migration_penalty
//!   score = (1.0 + raw * 999.0) as i32     // truncates toward zero
//!
//! Sizes use powers of two so the component fractions are exact in f64; the only
//! floating boundary is the perfect score (raw == 1.0 -> ~1000), which is
//! asserted as a 999..=1000 range to absorb the last-ULP jitter of `0.4+0.4+0.2`.

use aetherd::bidder::{Bidder, BidderConfig};
use aetherd::telemetry::SystemMetrics;

const GIB: u64 = 1024 * 1024 * 1024;

/// Baseline "perfect" node: full memory/disk, zero CPU load, cool, no migrations.
/// With a zero-resource request this scores the maximum (raw == 1.0).
fn healthy() -> SystemMetrics {
    SystemMetrics {
        load_one: 0.0,
        load_five: 0.0,
        load_fifteen: 0.0,
        mem_total: 16 * GIB,
        mem_available: 16 * GIB,
        disk_total: 100 * GIB,
        disk_available: 100 * GIB,
        nvme_temp: 40.0,
        cpu_cores: 8,
        active_migrations: 0,
    }
}

fn bidder() -> Bidder {
    Bidder::new(BidderConfig::default())
}

// --------------------------------------------------------------------------
// Maximum score & weight split
// --------------------------------------------------------------------------

#[test]
fn perfect_node_scores_maximum() {
    // raw = 1.0 -> score ~ 1000 (range absorbs f64 rounding of 0.4+0.4+0.2).
    let score = bidder().calculate_bid(&healthy(), 1, 0, 0);
    assert!(
        (999..=1000).contains(&score),
        "expected ~1000 for a perfect node, got {score}"
    );
}

#[test]
fn memory_weight_is_40_percent() {
    // Half the memory free (mem_score = 0.5), everything else full.
    // raw = 0.5*0.4 + 1.0*0.4 + 1.0*0.2 = 0.8 -> 1 + 0.8*999 = 800.2 -> 800
    let mut m = healthy();
    m.mem_available = 8 * GIB; // 8 / 16 = 0.5
    let score = bidder().calculate_bid(&m, 1, 0, 0);
    assert_eq!(score, 800);
}

#[test]
fn disk_weight_is_20_percent() {
    // Half the disk free (disk_score = 0.5), memory/cpu full.
    // raw = 1.0*0.4 + 1.0*0.4 + 0.5*0.2 = 0.9 -> 900.1 -> 900
    let mut m = healthy();
    m.disk_available = 50 * GIB; // 50 / 100 = 0.5
    let score = bidder().calculate_bid(&m, 1, 0, 0);
    assert_eq!(score, 900);
}

#[test]
fn cpu_weight_is_40_percent() {
    // load 8 over 8 cores => ratio 1.0, cpu_score = 1 - 1.0/2.0 = 0.5.
    // raw = 1.0*0.4 + 0.5*0.4 + 1.0*0.2 = 0.8 -> 800
    let mut m = healthy();
    m.load_one = 8.0; // ratio = 8/8 = 1.0
    let score = bidder().calculate_bid(&m, 1, 0, 0);
    assert_eq!(score, 800);
}

// --------------------------------------------------------------------------
// CPU-load-ratio boundary: equal-to-max is allowed, just-above rejects
// --------------------------------------------------------------------------

#[test]
fn cpu_ratio_equal_to_max_is_accepted() {
    // ratio exactly 2.0 (== max_cpu_load) -> cpu_score = 0, NOT rejected.
    // raw = 1.0*0.4 + 0.0*0.4 + 1.0*0.2 = 0.6 -> 600.4 -> 600
    let mut m = healthy();
    m.cpu_cores = 4;
    m.load_one = 8.0; // ratio = 8/4 = 2.0
    let score = bidder().calculate_bid(&m, 1, 0, 0);
    assert_eq!(score, 600);
}

#[test]
fn cpu_ratio_just_above_max_is_rejected() {
    let mut m = healthy();
    m.cpu_cores = 4;
    m.load_one = 8.001; // ratio > 2.0
    let score = bidder().calculate_bid(&m, 1, 0, 0);
    assert_eq!(score, -1);
}

// --------------------------------------------------------------------------
// Temperature gradient (previously only the >= critical reject was tested)
// --------------------------------------------------------------------------

#[test]
fn temperature_at_or_below_60_has_no_penalty() {
    let mut m = healthy();
    m.nvme_temp = 60.0; // penalty applies only for temp > 60.0
    let score = bidder().calculate_bid(&m, 1, 0, 0);
    assert!(
        (999..=1000).contains(&score),
        "60C must not penalise, got {score}"
    );
}

#[test]
fn temperature_gradient_is_linear_60_to_80() {
    let b = bidder();

    // 70C -> penalty (80-70)/(80-60) = 0.5 -> raw 0.5 -> 500.5 -> 500
    let mut m70 = healthy();
    m70.nvme_temp = 70.0;
    assert_eq!(b.calculate_bid(&m70, 1, 0, 0), 500);

    // 75C -> penalty (80-75)/20 = 0.25 -> raw 0.25 -> 250.75 -> 250
    let mut m75 = healthy();
    m75.nvme_temp = 75.0;
    assert_eq!(b.calculate_bid(&m75, 1, 0, 0), 250);
}

#[test]
fn temperature_at_critical_is_rejected() {
    let mut m = healthy();
    m.nvme_temp = 80.0; // >= critical_temp
    assert_eq!(bidder().calculate_bid(&m, 1, 0, 0), -1);
}

// --------------------------------------------------------------------------
// Migration penalty: each active migration removes 15%, flooring at zero
// --------------------------------------------------------------------------

#[test]
fn migration_penalty_scales_linearly() {
    let b = bidder();
    let mut m = healthy();

    m.active_migrations = 1; // penalty 0.85 -> 1 + 0.85*999 = 850.15 -> 850
    assert_eq!(b.calculate_bid(&m, 1, 0, 0), 850);

    m.active_migrations = 2; // penalty 0.70 -> 700.3 -> 700
    assert_eq!(b.calculate_bid(&m, 1, 0, 0), 700);

    m.active_migrations = 5; // penalty 0.25 -> 250.75 -> 250
    assert_eq!(b.calculate_bid(&m, 1, 0, 0), 250);

    m.active_migrations = 6; // penalty 0.10 -> 100.9 -> 100
    assert_eq!(b.calculate_bid(&m, 1, 0, 0), 100);
}

#[test]
fn migration_penalty_floors_at_zero() {
    let b = bidder();
    let mut m = healthy();

    // 7 migrations -> 1 - 1.05 clamps to 0 -> raw 0 -> score 1 (still a valid bid)
    m.active_migrations = 7;
    assert_eq!(b.calculate_bid(&m, 1, 0, 0), 1);

    m.active_migrations = 20;
    assert_eq!(b.calculate_bid(&m, 1, 0, 0), 1);
}

// --------------------------------------------------------------------------
// Penalties are multiplicative (temp * migration)
// --------------------------------------------------------------------------

#[test]
fn temperature_and_migration_penalties_compound() {
    // 70C (0.5) and one migration (0.85): raw = 1.0 * 0.5 * 0.85 = 0.425
    // -> 1 + 0.425*999 = 425.575 -> 425
    let mut m = healthy();
    m.nvme_temp = 70.0;
    m.active_migrations = 1;
    assert_eq!(bidder().calculate_bid(&m, 1, 0, 0), 425);
}

// --------------------------------------------------------------------------
// Request-boundary edges
// --------------------------------------------------------------------------

#[test]
fn request_exactly_equal_to_available_is_accepted() {
    // Request == available memory: not rejected (check is strictly greater-than),
    // mem_left = 0 so mem_score = 0.
    // raw = 0.0*0.4 + 1.0*0.4 + 1.0*0.2 = 0.6 -> 600.4 -> 600
    let mut m = healthy();
    m.mem_available = 8 * GIB;
    let score = bidder().calculate_bid(&m, 1, (8 * GIB) as i64, 0);
    assert_eq!(score, 600);
}

#[test]
fn request_one_byte_over_available_is_rejected() {
    let mut m = healthy();
    m.mem_available = 8 * GIB;
    let score = bidder().calculate_bid(&m, 1, (8 * GIB) as i64 + 1, 0);
    assert_eq!(score, -1);
}

#[test]
fn non_positive_cpu_request_is_rejected() {
    let b = bidder();
    let m = healthy();
    assert_eq!(b.calculate_bid(&m, 0, 0, 0), -1);
    assert_eq!(b.calculate_bid(&m, -1, 0, 0), -1);
}

#[test]
fn negative_resource_requests_are_rejected() {
    let b = bidder();
    let m = healthy();
    assert_eq!(b.calculate_bid(&m, 1, -1, 0), -1);
    assert_eq!(b.calculate_bid(&m, 1, 0, -1), -1);
}

#[test]
fn zero_cpu_cores_is_rejected() {
    let mut m = healthy();
    m.cpu_cores = 0;
    assert_eq!(bidder().calculate_bid(&m, 1, 0, 0), -1);
}
