// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Edge-case tests for the deterministic tie-breaker.
//!
//! The in-module unit tests already cover the happy path of each tier (density,
//! SSD wear, slot fallback) and slot parsing. This suite covers the boundaries
//! that make the resolver *deterministic and total*:
//!   * empty / single-candidate handling,
//!   * tier precedence (density dominates wear),
//!   * NaN SSD wear degrading gracefully to the slot fallback, and
//!   * error propagation when a candidate has an unparseable node id.

use aether_aggregator::tie_breaker::{resolve_tie, TieBreakerCandidate};
use std::collections::HashMap;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn candidate(node_id: &str, ssd_wear: f64) -> TieBreakerCandidate {
    TieBreakerCandidate {
        node_id: node_id.to_string(),
        ssd_wear,
    }
}

#[test]
fn empty_candidate_set_is_an_error() {
    let winner = resolve_tie(&[], &HashMap::new());
    assert!(winner.is_err());
}

#[test]
fn single_candidate_is_returned_without_slot_parsing() -> TestResult {
    // The single-candidate fast path returns the entry directly, so even an
    // otherwise-unparseable node id is accepted.
    let winner = resolve_tie(&[candidate("not-a-blade-id", 0.5)], &HashMap::new())?;
    assert_eq!(winner.node_id, "not-a-blade-id");
    Ok(())
}

#[test]
fn density_dominates_ssd_wear() -> TestResult {
    // blade-02 has higher wear (0.90) but zero adjacent density.
    // blade-04 has lower wear (0.10) but high adjacent density (slot 5 = 10 VMs).
    // Density is tier 1, so blade-02 must win despite its worse wear.
    let candidates = vec![candidate("blade-02", 0.90), candidate("blade-04", 0.10)];

    let mut chassis = HashMap::new();
    chassis.insert(3, 0); // shared neighbour, no load
    chassis.insert(5, 10); // neighbour of blade-04 only

    let winner = resolve_tie(&candidates, &chassis)?;
    assert_eq!(winner.node_id, "blade-02");
    Ok(())
}

#[test]
fn nan_ssd_wear_falls_through_to_slot_number() -> TestResult {
    // Equal density (empty chassis map). One candidate has NaN wear, which
    // partial_cmp reports as neither-less-nor-greater; the resolver must not
    // panic and must fall through to the deterministic slot tiebreaker.
    let candidates = vec![candidate("blade-05", f64::NAN), candidate("blade-02", 0.20)];

    let winner = resolve_tie(&candidates, &HashMap::new())?;
    // Lower slot wins the fallback.
    assert_eq!(winner.node_id, "blade-02");
    Ok(())
}

#[test]
fn unparseable_node_id_among_many_propagates_error() {
    // With more than one candidate, every node id is slot-parsed up front; an
    // invalid id makes the whole resolution fail rather than silently drop it.
    let candidates = vec![candidate("blade-01", 0.10), candidate("node-99", 0.10)];
    let winner = resolve_tie(&candidates, &HashMap::new());
    assert!(winner.is_err());
}

#[test]
fn three_way_tie_resolves_in_full_tier_order() -> TestResult {
    // Equal density and equal wear across all three -> slot number decides.
    let candidates = vec![
        candidate("blade-09", 0.30),
        candidate("blade-03", 0.30),
        candidate("blade-07", 0.30),
    ];
    let winner = resolve_tie(&candidates, &HashMap::new())?;
    assert_eq!(winner.node_id, "blade-03");
    Ok(())
}
