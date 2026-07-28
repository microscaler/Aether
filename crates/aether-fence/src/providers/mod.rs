// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Vendor chassis drivers.
//!
//! All current drivers speak DMTF Redfish and share the [`redfish::RedfishClient`]
//! core; each vendor module supplies only its mapping from a blade slot to a
//! Redfish `ComputerSystem` id. To add a new Redfish vendor (e.g. a generic
//! BMC or Lenovo XClarity), add a module here that wraps `RedfishClient` and
//! implements [`crate::chassis::ChassisManager`] — see [`dell_idrac`] as the
//! reference example. Non-Redfish transports (IPMI, OA/SOAP) would add a sibling
//! module that implements the same trait without `RedfishClient`.

pub mod dell_idrac;
pub mod hpe_ilo;
pub mod redfish;

pub use dell_idrac::DellIdracProvider;
pub use hpe_ilo::HpeIloProvider;
