// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Dell iDRAC chassis driver (Redfish).
//!
//! iDRAC manages a single host and exposes it under the fixed embedded system id
//! `System.Embedded.1`, so every slot addressed through a given iDRAC resolves to
//! that id. This driver is the reference example for adding a new Redfish vendor:
//! it reuses [`RedfishClient`] wholesale and only overrides the slot-to-system-id
//! mapping.

use crate::chassis::{ChassisManager, FencingError, PowerStatus};
use crate::providers::redfish::RedfishClient;
use async_trait::async_trait;

/// A [`ChassisManager`] backed by a Dell iDRAC controller's Redfish API.
pub struct DellIdracProvider {
    redfish: RedfishClient,
}

impl DellIdracProvider {
    /// Create a provider targeting an iDRAC endpoint, e.g. `https://idrac.example`.
    pub fn new(base_url: String, username: String, password: String) -> Self {
        Self {
            redfish: RedfishClient::new(base_url, username, password),
        }
    }

    /// iDRAC addresses its host as the embedded system id, regardless of slot.
    fn system_id(_slot: u8) -> String {
        "System.Embedded.1".to_string()
    }
}

#[async_trait]
impl ChassisManager for DellIdracProvider {
    async fn power_off(&self, slot: u8) -> Result<(), FencingError> {
        // ForceOff is the STONITH action: an immediate hard power cut.
        log::warn!("Fencing blade slot {slot} (ForceOff) via Dell iDRAC");
        self.redfish.reset(&Self::system_id(slot), "ForceOff").await
    }

    async fn power_on(&self, slot: u8) -> Result<(), FencingError> {
        self.redfish.reset(&Self::system_id(slot), "On").await
    }

    async fn get_power_status(&self, slot: u8) -> Result<PowerStatus, FencingError> {
        self.redfish.power_state(&Self::system_id(slot)).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_maps_to_embedded_system_id() {
        assert_eq!(DellIdracProvider::system_id(1), "System.Embedded.1");
        assert_eq!(DellIdracProvider::system_id(9), "System.Embedded.1");
    }
}
