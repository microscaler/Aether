// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Integration test: drive the fencing abstraction through a trait object, the
//! way the aggregator's HA recovery loop will hold it (`Box<dyn ChassisManager>`).
//! This also proves the async trait is object-safe.

use aether_fence::{
    ChassisManager, DellIdracProvider, HpeIloProvider, MockChassisManager, PowerStatus,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[tokio::test]
async fn fence_and_recover_via_trait_object() -> TestResult {
    let mgr: Box<dyn ChassisManager> = Box::new(MockChassisManager::new());

    // A freshly-observed slot is Unknown until acted upon.
    assert_eq!(mgr.get_power_status(7).await?, PowerStatus::Unknown);

    // Fence it (hard power-off), then bring it back.
    mgr.power_off(7).await?;
    assert_eq!(mgr.get_power_status(7).await?, PowerStatus::PoweredOff);

    mgr.power_on(7).await?;
    assert_eq!(mgr.get_power_status(7).await?, PowerStatus::PoweredOn);

    Ok(())
}

#[test]
fn redfish_vendor_drivers_are_object_safe_chassis_managers() {
    // Both vendor drivers satisfy `ChassisManager` and coerce to a trait object,
    // proving the shared-Redfish-core + thin-adapter pattern is wired correctly.
    // Construction only — no network calls are made.
    let _hpe: Box<dyn ChassisManager> = Box::new(HpeIloProvider::new(
        "https://ilo".to_string(),
        "u".to_string(),
        "p".to_string(),
    ));
    let _dell: Box<dyn ChassisManager> = Box::new(DellIdracProvider::new(
        "https://idrac".to_string(),
        "u".to_string(),
        "p".to_string(),
    ));
}
