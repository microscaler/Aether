// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! In-memory [`ChassisManager`] for tests and local development.

use crate::chassis::{ChassisManager, FencingError, PowerStatus};
use async_trait::async_trait;
use std::collections::HashMap;
use tokio::sync::Mutex;

/// Records per-slot power state in memory. Unknown slots report
/// [`PowerStatus::Unknown`] until acted upon. Never fails.
pub struct MockChassisManager {
    states: Mutex<HashMap<u8, PowerStatus>>,
}

impl MockChassisManager {
    /// Create an empty mock chassis with no known slot states.
    pub fn new() -> Self {
        Self {
            states: Mutex::new(HashMap::new()),
        }
    }
}

impl Default for MockChassisManager {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ChassisManager for MockChassisManager {
    async fn power_off(&self, slot: u8) -> Result<(), FencingError> {
        self.states
            .lock()
            .await
            .insert(slot, PowerStatus::PoweredOff);
        Ok(())
    }

    async fn power_on(&self, slot: u8) -> Result<(), FencingError> {
        self.states
            .lock()
            .await
            .insert(slot, PowerStatus::PoweredOn);
        Ok(())
    }

    async fn get_power_status(&self, slot: u8) -> Result<PowerStatus, FencingError> {
        Ok(self
            .states
            .lock()
            .await
            .get(&slot)
            .copied()
            .unwrap_or(PowerStatus::Unknown))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unknown_slot_reports_unknown() {
        let m = MockChassisManager::new();
        assert_eq!(m.get_power_status(5).await.unwrap(), PowerStatus::Unknown);
    }

    #[tokio::test]
    async fn power_off_then_on_transitions_state() {
        let m = MockChassisManager::new();

        m.power_off(2).await.unwrap();
        assert_eq!(
            m.get_power_status(2).await.unwrap(),
            PowerStatus::PoweredOff
        );

        m.power_on(2).await.unwrap();
        assert_eq!(m.get_power_status(2).await.unwrap(), PowerStatus::PoweredOn);
    }

    #[tokio::test]
    async fn slots_are_tracked_independently() {
        let m = MockChassisManager::new();
        m.power_off(1).await.unwrap();
        m.power_on(2).await.unwrap();

        assert_eq!(
            m.get_power_status(1).await.unwrap(),
            PowerStatus::PoweredOff
        );
        assert_eq!(m.get_power_status(2).await.unwrap(), PowerStatus::PoweredOn);
        assert_eq!(m.get_power_status(3).await.unwrap(), PowerStatus::Unknown);
    }

    #[tokio::test]
    async fn default_is_equivalent_to_new() {
        let m = MockChassisManager::default();
        assert_eq!(m.get_power_status(1).await.unwrap(), PowerStatus::Unknown);
    }
}
