// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Core fencing abstraction: the [`ChassisManager`] trait and its result types.

use async_trait::async_trait;

/// Power state of a blade slot as reported by its chassis controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerStatus {
    /// The slot is powered on.
    PoweredOn,
    /// The slot is powered off.
    PoweredOff,
    /// The state could not be determined (transitional or unrecognized).
    Unknown,
}

/// Errors raised by out-of-band chassis power operations.
#[derive(Debug, thiserror::Error)]
pub enum FencingError {
    /// The underlying HTTP transport failed (connection, TLS, timeout).
    #[error("HTTP transport error: {0}")]
    Http(#[from] reqwest::Error),
    /// The controller returned a non-success Redfish status.
    #[error("Redfish API returned status {status}: {message}")]
    Api {
        /// HTTP status code returned by the controller.
        status: u16,
        /// Response body (if any) for diagnostics.
        message: String,
    },
    /// Authentication with the chassis controller failed (HTTP 401).
    #[error("authentication failed for chassis controller")]
    Authentication,
    /// A Redfish response could not be parsed into the expected shape.
    #[error("failed to parse Redfish response: {0}")]
    Parse(String),
}

/// Out-of-band chassis power / fencing operations (STONITH).
///
/// Implementations talk to a specific vendor's baseboard management controller
/// (e.g. HPE iLO via Redfish). `slot` identifies the physical blade slot within
/// the chassis.
#[async_trait]
pub trait ChassisManager: Send + Sync {
    /// Force a hard power-off of the given blade slot. This is the fencing
    /// (STONITH) action: an immediate power cut, not a graceful shutdown.
    async fn power_off(&self, slot: u8) -> Result<(), FencingError>;

    /// Power on the given blade slot.
    async fn power_on(&self, slot: u8) -> Result<(), FencingError>;

    /// Query the current power state of the given blade slot.
    async fn get_power_status(&self, slot: u8) -> Result<PowerStatus, FencingError>;
}
