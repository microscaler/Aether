// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Shared DMTF Redfish client used by all Redfish-family chassis drivers.
//!
//! HPE iLO, Dell iDRAC, and generic Redfish BMCs all speak the same Redfish
//! power API; they differ only in how a blade slot maps to a `ComputerSystem`
//! id. Vendor drivers ([`super::hpe_ilo`], [`super::dell_idrac`], ...) own that
//! mapping and delegate the actual HTTP work here.

use crate::chassis::{FencingError, PowerStatus};
use std::time::Duration;

/// A minimal DMTF Redfish client for power control over a BMC endpoint.
///
/// Authenticates with HTTP Basic auth (accepted by iLO and iDRAC on every
/// request) and disables certificate validation, since BMCs ship self-signed
/// certificates on the management network.
pub struct RedfishClient {
    client: reqwest::Client,
    base_url: String,
    username: String,
    password: String,
}

impl RedfishClient {
    /// Create a client for a BMC endpoint, e.g. `https://ilo.example`. A trailing
    /// slash on `base_url` is trimmed.
    pub fn new(base_url: String, username: String, password: String) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .danger_accept_invalid_certs(true)
            .build()
            .unwrap_or_default();
        Self {
            client,
            base_url: base_url.trim_end_matches('/').to_string(),
            username,
            password,
        }
    }

    /// Redfish resource path for a `ComputerSystem`.
    fn resource_path(system_id: &str) -> String {
        format!("/redfish/v1/Systems/{system_id}")
    }

    /// Redfish `ComputerSystem.Reset` action path.
    fn reset_action_path(system_id: &str) -> String {
        format!("/redfish/v1/Systems/{system_id}/Actions/ComputerSystem.Reset")
    }

    /// Compose an absolute URL from the (trimmed) base and a Redfish path.
    fn full_url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Map a Redfish `PowerState` string to a [`PowerStatus`].
    fn parse_power_state(state: &str) -> PowerStatus {
        match state {
            "On" => PowerStatus::PoweredOn,
            "Off" => PowerStatus::PoweredOff,
            // "PoweringOn" / "PoweringOff" / anything else are transitional.
            _ => PowerStatus::Unknown,
        }
    }

    /// Issue a `ComputerSystem.Reset` with the given Redfish `ResetType`
    /// (e.g. `"ForceOff"`, `"On"`) against the given system id.
    pub async fn reset(&self, system_id: &str, reset_type: &str) -> Result<(), FencingError> {
        let url = self.full_url(&Self::reset_action_path(system_id));
        let response = self
            .client
            .post(&url)
            .basic_auth(&self.username, Some(&self.password))
            .json(&serde_json::json!({ "ResetType": reset_type }))
            .send()
            .await?;

        let status = response.status();
        if status.is_success() {
            Ok(())
        } else if status.as_u16() == 401 {
            Err(FencingError::Authentication)
        } else {
            let message = response.text().await.unwrap_or_default();
            Err(FencingError::Api {
                status: status.as_u16(),
                message,
            })
        }
    }

    /// Query the `PowerState` of the given system id.
    pub async fn power_state(&self, system_id: &str) -> Result<PowerStatus, FencingError> {
        let url = self.full_url(&Self::resource_path(system_id));
        let response = self
            .client
            .get(&url)
            .basic_auth(&self.username, Some(&self.password))
            .send()
            .await?;

        let status = response.status();
        if status.as_u16() == 401 {
            return Err(FencingError::Authentication);
        }
        if !status.is_success() {
            let message = response.text().await.unwrap_or_default();
            return Err(FencingError::Api {
                status: status.as_u16(),
                message,
            });
        }

        let body: serde_json::Value = response.json().await?;
        let state = body
            .get("PowerState")
            .and_then(|v| v.as_str())
            .ok_or_else(|| FencingError::Parse("missing PowerState field".to_string()))?;
        Ok(Self::parse_power_state(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_and_reset_paths_are_redfish_shaped() {
        assert_eq!(RedfishClient::resource_path("1"), "/redfish/v1/Systems/1");
        assert_eq!(
            RedfishClient::resource_path("System.Embedded.1"),
            "/redfish/v1/Systems/System.Embedded.1"
        );
        assert_eq!(
            RedfishClient::reset_action_path("1"),
            "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset"
        );
    }

    #[test]
    fn power_state_parsing_maps_known_and_unknown() {
        assert_eq!(
            RedfishClient::parse_power_state("On"),
            PowerStatus::PoweredOn
        );
        assert_eq!(
            RedfishClient::parse_power_state("Off"),
            PowerStatus::PoweredOff
        );
        assert_eq!(
            RedfishClient::parse_power_state("PoweringOn"),
            PowerStatus::Unknown
        );
        assert_eq!(RedfishClient::parse_power_state(""), PowerStatus::Unknown);
    }

    #[test]
    fn base_url_trailing_slash_is_trimmed() {
        let c = RedfishClient::new(
            "https://bmc.example/".to_string(),
            "admin".to_string(),
            "secret".to_string(),
        );
        assert_eq!(c.full_url("/redfish/v1"), "https://bmc.example/redfish/v1");
    }
}
