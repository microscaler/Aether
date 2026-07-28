// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Aether fencing controller — out-of-band chassis power control (STONITH).
//!
//! This crate provides the [`ChassisManager`] trait, an [`HpeIloProvider`] driver
//! that speaks the DMTF Redfish API to HPE iLO 5 controllers, and a
//! [`MockChassisManager`] for tests and local development. The aggregator's HA
//! recovery loop uses a `ChassisManager` to hard-power-off a partitioned node
//! before its volumes are cloned or its VMs are re-auctioned, guaranteeing a
//! rogue node cannot corrupt shared state.

pub mod chassis;
pub mod mock;
pub mod providers;

pub use chassis::{ChassisManager, FencingError, PowerStatus};
pub use mock::MockChassisManager;
pub use providers::{DellIdracProvider, HpeIloProvider};
