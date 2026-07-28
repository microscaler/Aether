//! Node-local runtime-class adapters.
//!
//! The Aggregator owns placement and sends a concrete runtime class to aetherd.
//! An adapter is subordinate to aetherd: it may implement VM mechanics, but it
//! must not accept an independent northbound scheduler for the same workload.

pub mod cylon_far;

use async_trait::async_trait;
use std::collections::HashMap;
use std::sync::Arc;

/// Runtime-neutral workload passed to a node adapter.
#[derive(Debug, Clone)]
pub struct RuntimeWorkload {
    /// Stable Aether workload identity.
    pub workload_uuid: String,
    /// Human-readable workload name.
    pub name: String,
    /// Requested virtual CPUs.
    pub cpu_limit: i32,
    /// Requested memory in bytes.
    pub memory_limit_bytes: i64,
    /// Runtime root image.
    pub image_uri: String,
    /// Opaque, runtime-specific non-secret configuration.
    pub config_json: Vec<u8>,
}

/// Runtime observation returned to the Aether control plane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RuntimeObservation {
    /// Runtime state (`RUNNING`, `FAILED`, and so on).
    pub state: String,
    /// Human-readable diagnostic message.
    pub message: String,
    /// Observed guest IP when known.
    pub ip_address: String,
    /// Observed guest MAC when known.
    pub mac_address: String,
}

/// Errors with stable gRPC mappings at the node boundary.
#[derive(Debug, thiserror::Error)]
pub enum RuntimeError {
    /// No workload exists under the requested identity.
    #[error("runtime workload not found")]
    NotFound,
    /// Runtime configuration violates the adapter contract.
    #[error("invalid runtime configuration: {0}")]
    InvalidConfig(String),
    /// The subordinate runtime is unavailable.
    #[error("runtime unavailable: {0}")]
    Unavailable(String),
    /// The subordinate runtime rejected or failed the operation.
    #[error("runtime operation failed: {0}")]
    Failed(String),
}

/// One node-local implementation of an Aether runtime class.
#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    /// Ensure a concrete workload exists, idempotently by workload UUID.
    async fn ensure(&self, workload: &RuntimeWorkload) -> Result<RuntimeObservation, RuntimeError>;

    /// Observe the concrete workload.
    async fn get(&self, workload_uuid: &str) -> Result<RuntimeObservation, RuntimeError>;

    /// Delete the concrete workload. Missing workloads are reported as `false`.
    async fn delete(&self, workload_uuid: &str) -> Result<bool, RuntimeError>;
}

/// Immutable registry of runtime-class name to adapter.
#[derive(Default)]
pub struct RuntimeRegistry {
    adapters: HashMap<String, Arc<dyn RuntimeAdapter>>,
}

impl RuntimeRegistry {
    /// Create an empty registry.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register or replace a runtime adapter.
    pub fn register(&mut self, runtime_class: impl Into<String>, adapter: Arc<dyn RuntimeAdapter>) {
        self.adapters.insert(runtime_class.into(), adapter);
    }

    /// Resolve an adapter by its exact runtime-class name.
    #[must_use]
    pub fn get(&self, runtime_class: &str) -> Option<Arc<dyn RuntimeAdapter>> {
        self.adapters.get(runtime_class).cloned()
    }
}
