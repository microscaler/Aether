// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! HPE iLO 5 chassis driver (Redfish).
//!
//! iLO exposes each managed server as a numeric `ComputerSystem` id, so a blade
//! slot maps directly to `/redfish/v1/Systems/{slot}`.

use crate::chassis::{ChassisManager, FencingError, PowerStatus};
use crate::providers::redfish::RedfishClient;
use async_trait::async_trait;

/// A [`ChassisManager`] backed by an HPE iLO 5 controller's Redfish API.
pub struct HpeIloProvider {
    redfish: RedfishClient,
}

impl HpeIloProvider {
    /// Create a provider targeting an iLO endpoint, e.g. `https://ilo.example`.
    pub fn new(base_url: String, username: String, password: String) -> Self {
        Self {
            redfish: RedfishClient::new(base_url, username, password),
        }
    }

    /// iLO maps a blade slot to a numeric `ComputerSystem` id.
    fn system_id(slot: u8) -> String {
        slot.to_string()
    }
}

#[async_trait]
impl ChassisManager for HpeIloProvider {
    async fn power_off(&self, slot: u8) -> Result<(), FencingError> {
        // ForceOff is the STONITH action: an immediate hard power cut.
        log::warn!("Fencing blade slot {slot} (ForceOff) via HPE iLO");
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
    fn slot_maps_to_numeric_system_id() {
        assert_eq!(HpeIloProvider::system_id(3), "3");
        assert_eq!(HpeIloProvider::system_id(16), "16");
    }
}
