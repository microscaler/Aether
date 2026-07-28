//! Durable northbound workload intent and reconciliation.
//!
//! Cylon supplies a stable workload UUID and logical resource intent. This
//! module persists that intent before placement, makes `EnsureWorkload`
//! idempotent, and reconciles it through the existing Aether placement path.

use crate::placement::PlacementRecord;
use crate::recovery::{DispatchObservation, PlacementService, WorkloadSpec};
use aether_auth::proto::{EnsureWorkloadRequest, WorkloadPhase, WorkloadStatus};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tonic::Status;

/// Normalized, durable workload intent used for idempotency comparisons.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadIntent {
    /// Stable caller-owned identity.
    pub workload_uuid: String,
    /// Human-readable name.
    pub name: String,
    /// Requested virtual CPUs.
    pub cpu_limit: i32,
    /// Requested memory in bytes.
    pub memory_limit_bytes: i64,
    /// Requested disk capacity in bytes.
    pub disk_limit_bytes: i64,
    /// Runtime root image.
    pub image_uri: String,
    /// Node-local runtime adapter.
    pub runtime_class: String,
    /// Runtime-specific non-secret configuration.
    pub runtime_config_json: Vec<u8>,
    /// Nodes explicitly excluded by policy.
    pub excluded_node_ids: Vec<String>,
    /// Optional anti-affinity group.
    pub anti_affinity_group: String,
    /// Infrastructure labels in deterministic key order.
    pub labels: BTreeMap<String, String>,
}

impl WorkloadIntent {
    fn from_request(mut request: EnsureWorkloadRequest) -> Result<Self, Status> {
        validate_request(&request)?;
        request.excluded_node_ids.sort();
        request.excluded_node_ids.dedup();
        if request.runtime_class == "cylon-far" && !request.runtime_config_json.is_empty() {
            let value: serde_json::Value = serde_json::from_slice(&request.runtime_config_json)
                .map_err(|error| {
                    Status::invalid_argument(format!("invalid runtime JSON: {error}"))
                })?;
            request.runtime_config_json = serde_json::to_vec(&value).map_err(|error| {
                Status::invalid_argument(format!("cannot normalize runtime JSON: {error}"))
            })?;
        }
        Ok(Self {
            workload_uuid: request.workload_uuid,
            name: request.name,
            cpu_limit: request.cpu_limit,
            memory_limit_bytes: request.memory_limit_bytes,
            disk_limit_bytes: request.disk_limit_bytes,
            image_uri: request.image_uri,
            runtime_class: request.runtime_class,
            runtime_config_json: request.runtime_config_json,
            excluded_node_ids: request.excluded_node_ids,
            anti_affinity_group: request.anti_affinity_group,
            labels: request.labels.into_iter().collect(),
        })
    }

    fn placement_spec(&self) -> WorkloadSpec {
        WorkloadSpec {
            workload_uuid: self.workload_uuid.clone(),
            name: self.name.clone(),
            cpu_request: self.cpu_limit,
            memory_request_bytes: self.memory_limit_bytes,
            disk_request_bytes: self.disk_limit_bytes,
            image_uri: self.image_uri.clone(),
            runtime_class: self.runtime_class.clone(),
            runtime_config_json: self.runtime_config_json.clone(),
            excluded_node_ids: self.excluded_node_ids.clone(),
            anti_affinity_group: self.anti_affinity_group.clone(),
            labels: self.labels.clone().into_iter().collect(),
        }
    }
}

/// Durable desired and observed state for one workload.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkloadRecord {
    /// Immutable intent for this workload UUID.
    pub intent: WorkloadIntent,
    /// Last durable lifecycle phase.
    pub phase: i32,
    /// Stable provider reference, independent of placement.
    pub provider_id: String,
    /// Last observed physical node.
    pub active_node_id: String,
    /// Last committed physical placement, retained across aggregator restarts.
    #[serde(default)]
    pub placement: Option<PlacementRecord>,
    /// Last reconciler/runtime message.
    pub message: String,
    /// Last observed guest IP.
    pub ip_address: String,
    /// Last observed guest MAC.
    pub mac_address: String,
}

impl WorkloadRecord {
    fn pending(intent: WorkloadIntent) -> Self {
        let provider_id = format!("aether://workloads/{}", intent.workload_uuid);
        Self {
            intent,
            phase: WorkloadPhase::Pending as i32,
            provider_id,
            active_node_id: String::new(),
            placement: None,
            message: "workload intent persisted".to_string(),
            ip_address: String::new(),
            mac_address: String::new(),
        }
    }

    fn status(&self) -> WorkloadStatus {
        WorkloadStatus {
            workload_uuid: self.intent.workload_uuid.clone(),
            phase: self.phase,
            provider_id: self.provider_id.clone(),
            active_node_id: self.active_node_id.clone(),
            message: self.message.clone(),
            ip_address: self.ip_address.clone(),
            mac_address: self.mac_address.clone(),
        }
    }

    fn set_phase(&mut self, phase: WorkloadPhase, message: impl Into<String>) {
        self.phase = phase as i32;
        self.message = message.into();
    }

    fn apply_observation(&mut self, observation: DispatchObservation) {
        self.phase = phase_from_runtime(&observation.state) as i32;
        self.message = observation.message;
        self.ip_address = observation.ip_address;
        if !observation.mac_address.is_empty() {
            self.mac_address = observation.mac_address;
        }
    }
}

/// Durable store abstraction. A future Kubernetes/CRD backend can implement the
/// same transactional surface without changing the northbound API.
#[async_trait]
pub trait WorkloadStore: Send + Sync {
    /// Fetch one record.
    async fn get(&self, workload_uuid: &str) -> Result<Option<WorkloadRecord>, String>;
    /// Atomically insert or replace one record.
    async fn put(&self, record: WorkloadRecord) -> Result<(), String>;
    /// Atomically remove one record.
    async fn delete(&self, workload_uuid: &str) -> Result<(), String>;
    /// Snapshot every record for reconciliation.
    async fn list(&self) -> Result<Vec<WorkloadRecord>, String>;
}

/// Atomic JSON-file workload store for single-aggregator deployments.
pub struct JsonWorkloadStore {
    path: PathBuf,
    records: Mutex<HashMap<String, WorkloadRecord>>,
}

impl JsonWorkloadStore {
    /// Open (or create) a store and validate its existing contents.
    pub async fn open(path: impl Into<PathBuf>) -> Result<Self, String> {
        let path = path.into();
        let records = load_records(&path).await?;
        Ok(Self {
            path,
            records: Mutex::new(records),
        })
    }

    async fn persist(&self, records: &HashMap<String, WorkloadRecord>) -> Result<(), String> {
        if let Some(parent) = self
            .path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|error| format!("create workload state directory: {error}"))?;
        }
        let bytes = serde_json::to_vec_pretty(records)
            .map_err(|error| format!("encode workload state: {error}"))?;
        let temporary = self.path.with_extension("json.tmp");
        tokio::fs::write(&temporary, bytes)
            .await
            .map_err(|error| format!("write workload state: {error}"))?;
        tokio::fs::rename(&temporary, &self.path)
            .await
            .map_err(|error| format!("commit workload state: {error}"))
    }
}

#[async_trait]
impl WorkloadStore for JsonWorkloadStore {
    async fn get(&self, workload_uuid: &str) -> Result<Option<WorkloadRecord>, String> {
        Ok(self.records.lock().await.get(workload_uuid).cloned())
    }

    async fn put(&self, record: WorkloadRecord) -> Result<(), String> {
        let mut records = self.records.lock().await;
        let mut next = records.clone();
        next.insert(record.intent.workload_uuid.clone(), record);
        self.persist(&next).await?;
        *records = next;
        Ok(())
    }

    async fn delete(&self, workload_uuid: &str) -> Result<(), String> {
        let mut records = self.records.lock().await;
        let mut next = records.clone();
        next.remove(workload_uuid);
        self.persist(&next).await?;
        *records = next;
        Ok(())
    }

    async fn list(&self) -> Result<Vec<WorkloadRecord>, String> {
        Ok(self.records.lock().await.values().cloned().collect())
    }
}

/// In-memory store for deterministic unit tests.
#[derive(Default)]
pub struct MemoryWorkloadStore {
    records: Mutex<HashMap<String, WorkloadRecord>>,
}

#[async_trait]
impl WorkloadStore for MemoryWorkloadStore {
    async fn get(&self, workload_uuid: &str) -> Result<Option<WorkloadRecord>, String> {
        Ok(self.records.lock().await.get(workload_uuid).cloned())
    }

    async fn put(&self, record: WorkloadRecord) -> Result<(), String> {
        self.records
            .lock()
            .await
            .insert(record.intent.workload_uuid.clone(), record);
        Ok(())
    }

    async fn delete(&self, workload_uuid: &str) -> Result<(), String> {
        self.records.lock().await.remove(workload_uuid);
        Ok(())
    }

    async fn list(&self) -> Result<Vec<WorkloadRecord>, String> {
        Ok(self.records.lock().await.values().cloned().collect())
    }
}

/// Reconciles durable workload intent with Aether placement and node runtime.
pub struct WorkloadController {
    placement: Arc<PlacementService>,
    store: Arc<dyn WorkloadStore>,
    transitions: Mutex<()>,
}

impl WorkloadController {
    /// Create a controller over one placement service and durable store.
    pub fn new(placement: Arc<PlacementService>, store: Arc<dyn WorkloadStore>) -> Self {
        Self {
            placement,
            store,
            transitions: Mutex::new(()),
        }
    }

    /// Persist and reconcile one idempotent workload intent.
    pub async fn ensure(&self, request: EnsureWorkloadRequest) -> Result<WorkloadStatus, Status> {
        let intent = WorkloadIntent::from_request(request)?;
        let _transition = self.transitions.lock().await;
        let existing = self
            .store
            .get(&intent.workload_uuid)
            .await
            .map_err(store_status)?;
        let mut record = match existing {
            Some(record) if record.intent != intent => {
                return Err(Status::already_exists(
                    "workload UUID already exists with different immutable intent",
                ));
            }
            Some(record) => record,
            None => WorkloadRecord::pending(intent),
        };

        if self
            .placement
            .get(&record.intent.workload_uuid)
            .await
            .is_none()
        {
            if let Some(placement) = record.placement.clone() {
                self.placement.restore(placement).await;
            }
        }

        if self
            .placement
            .get(&record.intent.workload_uuid)
            .await
            .is_some()
        {
            return self.reconcile_record(record).await;
        }

        self.store.put(record.clone()).await.map_err(store_status)?;
        record.set_phase(WorkloadPhase::Bidding, "running physical admission auction");
        self.store.put(record.clone()).await.map_err(store_status)?;
        record.set_phase(WorkloadPhase::Provisioning, "dispatching selected runtime");
        self.store.put(record.clone()).await.map_err(store_status)?;

        if let Err(error) = self.placement.place(record.intent.placement_spec()).await {
            record.set_phase(WorkloadPhase::Failed, error.clone());
            self.store.put(record).await.map_err(store_status)?;
            return Err(placement_status(error));
        }
        self.running_record(record).await
    }

    /// Fetch and reconcile one workload's observed runtime state.
    pub async fn get(&self, workload_uuid: &str) -> Result<WorkloadStatus, Status> {
        // Reconciliation persists an observation, so serialize it with ensure
        // and delete. Otherwise a get racing a successful delete could write
        // its stale record back into the durable store.
        let _transition = self.transitions.lock().await;
        let record = self
            .store
            .get(workload_uuid)
            .await
            .map_err(store_status)?
            .ok_or_else(|| Status::not_found("workload not found"))?;
        self.reconcile_record(record).await
    }

    /// Ensure physical deletion, then remove durable intent.
    pub async fn delete(&self, workload_uuid: &str) -> Result<bool, Status> {
        let _transition = self.transitions.lock().await;
        let Some(mut record) = self.store.get(workload_uuid).await.map_err(store_status)? else {
            return Ok(false);
        };
        record.set_phase(WorkloadPhase::Terminating, "deleting node runtime");
        self.store.put(record.clone()).await.map_err(store_status)?;
        if self.placement.get(workload_uuid).await.is_none() {
            if let Some(placement) = record.placement.clone() {
                self.placement.restore(placement).await;
            }
        }
        match self.placement.delete(workload_uuid).await {
            Ok(_) => {
                self.store
                    .delete(workload_uuid)
                    .await
                    .map_err(store_status)?;
                Ok(true)
            }
            Err(error) => {
                record.set_phase(WorkloadPhase::Failed, format!("delete failed: {error}"));
                self.store.put(record).await.map_err(store_status)?;
                Err(Status::unavailable(error))
            }
        }
    }

    /// Reconcile all durable intents. Best-effort; one failure does not block the rest.
    pub async fn reconcile_all(&self) -> Result<(), String> {
        let records = self.store.list().await?;
        for record in records {
            if record.phase == WorkloadPhase::Terminating as i32 {
                let _ = self.delete(&record.intent.workload_uuid).await;
            } else {
                let _ = self.ensure(record.intent.clone().into_request()).await;
            }
        }
        Ok(())
    }

    async fn running_record(&self, mut record: WorkloadRecord) -> Result<WorkloadStatus, Status> {
        let placement = self
            .placement
            .get(&record.intent.workload_uuid)
            .await
            .ok_or_else(|| Status::internal("placement commit disappeared"))?;
        record.active_node_id = placement.node_id.clone();
        record.ip_address = placement.ip_address.clone();
        record.mac_address = placement.mac_address.clone();
        record.set_phase(WorkloadPhase::Running, placement.message.clone());
        record.placement = Some(placement);
        self.store.put(record.clone()).await.map_err(store_status)?;
        Ok(record.status())
    }

    async fn reconcile_record(&self, mut record: WorkloadRecord) -> Result<WorkloadStatus, Status> {
        if self
            .placement
            .get(&record.intent.workload_uuid)
            .await
            .is_none()
        {
            if let Some(placement) = record.placement.clone() {
                self.placement.restore(placement).await;
            } else {
                return Ok(record.status());
            }
        }
        match self.placement.reconcile(&record.intent.workload_uuid).await {
            Ok(observation) => {
                record.apply_observation(observation);
                if let Some(placement) = self.placement.get(&record.intent.workload_uuid).await {
                    record.active_node_id = placement.node_id.clone();
                    record.placement = Some(placement);
                }
            }
            Err(error) => {
                record.set_phase(WorkloadPhase::Failed, format!("reconcile failed: {error}"));
            }
        }
        self.store.put(record.clone()).await.map_err(store_status)?;
        Ok(record.status())
    }
}

impl WorkloadIntent {
    fn into_request(self) -> EnsureWorkloadRequest {
        EnsureWorkloadRequest {
            workload_uuid: self.workload_uuid,
            name: self.name,
            cpu_limit: self.cpu_limit,
            memory_limit_bytes: self.memory_limit_bytes,
            disk_limit_bytes: self.disk_limit_bytes,
            image_uri: self.image_uri,
            runtime_class: self.runtime_class,
            runtime_config_json: self.runtime_config_json,
            excluded_node_ids: self.excluded_node_ids,
            anti_affinity_group: self.anti_affinity_group,
            labels: self.labels.into_iter().collect(),
        }
    }
}

async fn load_records(path: &Path) -> Result<HashMap<String, WorkloadRecord>, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map_err(|error| format!("decode workload state {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(HashMap::new()),
        Err(error) => Err(format!("read workload state {}: {error}", path.display())),
    }
}

fn validate_request(request: &EnsureWorkloadRequest) -> Result<(), Status> {
    if request.workload_uuid.trim().is_empty() {
        return Err(Status::invalid_argument("workload_uuid must not be empty"));
    }
    if request.name.trim().is_empty() {
        return Err(Status::invalid_argument("name must not be empty"));
    }
    if request.cpu_limit <= 0 || request.memory_limit_bytes <= 0 || request.disk_limit_bytes <= 0 {
        return Err(Status::invalid_argument(
            "CPU, memory, and disk limits must be positive",
        ));
    }
    if request.runtime_class.trim().is_empty() {
        return Err(Status::invalid_argument("runtime_class must not be empty"));
    }
    if request.image_uri.trim().is_empty() {
        return Err(Status::invalid_argument("image_uri must not be empty"));
    }
    if request.runtime_config_json.len() > 64 * 1024 {
        return Err(Status::invalid_argument(
            "runtime_config_json exceeds 64 KiB",
        ));
    }
    if request.runtime_class == "cylon-far" {
        if request.cpu_limit > i32::from(u8::MAX) {
            return Err(Status::invalid_argument(
                "cylon-far cpu_limit exceeds the Firecracker runtime",
            ));
        }
        validate_cylon_runtime_config(&request.runtime_config_json)?;
    } else if request.runtime_class == "aether-kvm" {
        validate_native_kvm_request(request)?;
    }
    Ok(())
}

fn validate_native_kvm_request(request: &EnsureWorkloadRequest) -> Result<(), Status> {
    if !request.runtime_config_json.is_empty() {
        return Err(Status::invalid_argument(
            "aether-kvm does not accept opaque runtime JSON",
        ));
    }
    if request.image_uri != request.image_uri.trim() {
        return Err(Status::invalid_argument(
            "aether-kvm image URI must not contain surrounding whitespace",
        ));
    }

    if request.image_uri.starts_with("oci://") {
        let url = parse_native_image_url("OCI", &request.image_uri)?;
        if url.host_str().is_none() || url.path().trim_matches('/').is_empty() {
            return Err(Status::invalid_argument(
                "OCI image URI must contain a registry host and repository",
            ));
        }
        reject_image_url_credentials("OCI", &url)?;
        return Ok(());
    }

    if request.image_uri.starts_with("file://") {
        let url = parse_native_image_url("file", &request.image_uri)?;
        reject_image_url_credentials("file", &url)?;
        if url.query().is_some() || url.fragment().is_some() || url.to_file_path().is_err() {
            return Err(Status::invalid_argument(
                "file image URI must be an absolute local path without query or fragment",
            ));
        }
        return Ok(());
    }

    if request.image_uri.starts_with("iscsi://") {
        let url = parse_native_image_url("iSCSI", &request.image_uri)?;
        reject_image_url_credentials("iSCSI", &url)?;
        if url.host_str().is_none() || url.path().trim_matches('/').is_empty() {
            return Err(Status::invalid_argument(
                "iSCSI image URI must contain a portal and IQN",
            ));
        }
        return Ok(());
    }

    if !Path::new(&request.image_uri).is_absolute() {
        return Err(Status::invalid_argument(
            "aether-kvm image must use oci://, file://, iscsi://, or an absolute local path",
        ));
    }
    Ok(())
}

fn parse_native_image_url(label: &str, raw: &str) -> Result<url::Url, Status> {
    url::Url::parse(raw)
        .map_err(|error| Status::invalid_argument(format!("invalid {label} image URI: {error}")))
}

fn reject_image_url_credentials(label: &str, url: &url::Url) -> Result<(), Status> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Status::invalid_argument(format!(
            "{label} image URI must not contain credentials"
        )));
    }
    Ok(())
}

fn validate_cylon_runtime_config(raw: &[u8]) -> Result<(), Status> {
    if raw.is_empty() {
        return Ok(());
    }
    let value: serde_json::Value = serde_json::from_slice(raw)
        .map_err(|error| Status::invalid_argument(format!("invalid runtime JSON: {error}")))?;
    let object = value
        .as_object()
        .ok_or_else(|| Status::invalid_argument("cylon-far runtime JSON must be an object"))?;
    let allowed = [
        "workspace_project",
        "workspace_git_url",
        "workspace_branch",
        "llm_router_url",
        "egress_billing_account_id",
    ];
    for (key, value) in object {
        if !allowed.contains(&key.as_str()) {
            return Err(Status::invalid_argument(format!(
                "unsupported or secret-bearing cylon-far field: {key}"
            )));
        }
        if !value.is_null() && !value.is_string() {
            return Err(Status::invalid_argument(format!(
                "cylon-far field {key} must be a string or null"
            )));
        }
    }
    if let Some(raw_url) = object
        .get("workspace_git_url")
        .and_then(|value| value.as_str())
    {
        validate_non_secret_url("workspace URL", raw_url)?;
    }
    if let Some(raw_url) = object
        .get("llm_router_url")
        .and_then(|value| value.as_str())
    {
        validate_non_secret_url("LLM router URL", raw_url)?;
    }

    let workspace_fields = ["workspace_project", "workspace_git_url", "workspace_branch"];
    let workspace_field_count = workspace_fields
        .iter()
        .filter(|field| {
            object
                .get(**field)
                .and_then(|value| value.as_str())
                .is_some_and(|value| !value.trim().is_empty())
        })
        .count();
    if workspace_field_count != 0 && workspace_field_count != workspace_fields.len() {
        return Err(Status::invalid_argument(
            "workspace project, git URL, and branch must be supplied together",
        ));
    }
    Ok(())
}

fn validate_non_secret_url(label: &str, raw: &str) -> Result<(), Status> {
    let url = url::Url::parse(raw)
        .map_err(|error| Status::invalid_argument(format!("invalid {label}: {error}")))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Status::invalid_argument(format!(
            "{label} must not contain credentials"
        )));
    }
    Ok(())
}

fn phase_from_runtime(state: &str) -> WorkloadPhase {
    match state {
        "RUNNING" | "CRYO_SLEEP" => WorkloadPhase::Running,
        "FAILED" | "DELETED" => WorkloadPhase::Failed,
        "CREATED" | "RESURRECTING" => WorkloadPhase::Provisioning,
        _ => WorkloadPhase::Pending,
    }
}

fn store_status(error: String) -> Status {
    Status::internal(format!("durable workload store: {error}"))
}

fn placement_status(error: String) -> Status {
    if error.contains("no node has capacity") {
        Status::resource_exhausted(error)
    } else {
        Status::unavailable(error)
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::identity::LocalMacAllocator;
    use crate::placement::PlacementRegistry;
    use crate::recovery::{PlacementTarget, WorkloadDispatcher, WorkloadPlacer};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tokio::sync::RwLock;

    struct FixedPlacer {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl WorkloadPlacer for FixedPlacer {
        async fn select_target(
            &self,
            _spec: &PlacementRecord,
            excluded_nodes: &[String],
        ) -> Result<Option<PlacementTarget>, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if excluded_nodes.iter().any(|node| node == "blade-7") {
                return Ok(None);
            }
            Ok(Some(PlacementTarget {
                node_id: "blade-7".to_string(),
                grpc_endpoint: "https://blade-7:50052".to_string(),
            }))
        }
    }

    struct LifecycleDispatcher {
        dispatches: AtomicUsize,
        observations: AtomicUsize,
        deletions: AtomicUsize,
        observation_fails: AtomicBool,
        deleted_runtime_classes: StdMutex<Vec<String>>,
    }

    impl Default for LifecycleDispatcher {
        fn default() -> Self {
            Self {
                dispatches: AtomicUsize::new(0),
                observations: AtomicUsize::new(0),
                deletions: AtomicUsize::new(0),
                observation_fails: AtomicBool::new(false),
                deleted_runtime_classes: StdMutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl WorkloadDispatcher for LifecycleDispatcher {
        async fn dispatch(
            &self,
            _target: &PlacementTarget,
            spec: &PlacementRecord,
        ) -> Result<DispatchObservation, String> {
            self.dispatches.fetch_add(1, Ordering::SeqCst);
            Ok(DispatchObservation {
                state: "RUNNING".to_string(),
                message: "running".to_string(),
                ip_address: "10.20.0.17".to_string(),
                mac_address: spec.mac_address.clone(),
            })
        }

        async fn observe(
            &self,
            _target: &PlacementTarget,
            _workload_uuid: &str,
        ) -> Result<DispatchObservation, String> {
            self.observations.fetch_add(1, Ordering::SeqCst);
            if self.observation_fails.load(Ordering::SeqCst) {
                return Err("node-local runtime registration is missing".to_string());
            }
            Ok(DispatchObservation {
                state: "RUNNING".to_string(),
                message: "observed running".to_string(),
                ip_address: "10.20.0.17".to_string(),
                mac_address: String::new(),
            })
        }

        async fn teardown(
            &self,
            _target: &PlacementTarget,
            spec: &PlacementRecord,
        ) -> Result<bool, String> {
            self.deletions.fetch_add(1, Ordering::SeqCst);
            self.deleted_runtime_classes
                .lock()
                .unwrap()
                .push(spec.runtime_class.clone());
            Ok(true)
        }
    }

    fn controller(
        store: Arc<dyn WorkloadStore>,
        placer: Arc<FixedPlacer>,
        dispatcher: Arc<LifecycleDispatcher>,
    ) -> WorkloadController {
        let placements = Arc::new(RwLock::new(PlacementRegistry::new()));
        let placement = Arc::new(PlacementService::new(
            placements,
            placer,
            dispatcher,
            Arc::new(LocalMacAllocator),
        ));
        WorkloadController::new(placement, store)
    }

    fn request(id: &str) -> EnsureWorkloadRequest {
        EnsureWorkloadRequest {
            workload_uuid: id.to_string(),
            name: id.to_string(),
            cpu_limit: 2,
            memory_limit_bytes: 1024 * 1024 * 1024,
            disk_limit_bytes: 8 * 1024 * 1024 * 1024,
            image_uri: "ghcr.io/microscaler/cylon-rootfs-ubuntu:latest".to_string(),
            runtime_class: "cylon-far".to_string(),
            runtime_config_json: br#"{
                "workspace_project":"cylon",
                "workspace_git_url":"https://github.com/microscaler/cylon.git",
                "workspace_branch":"main"
            }"#
            .to_vec(),
            excluded_node_ids: vec!["blade-9".to_string(), "blade-9".to_string()],
            anti_affinity_group: "colony-a".to_string(),
            labels: HashMap::new(),
        }
    }

    #[test]
    fn intent_normalizes_exclusions_and_has_stable_provider_id() {
        let intent = WorkloadIntent::from_request(request("swarm-1")).unwrap();
        assert_eq!(intent.excluded_node_ids, vec!["blade-9"]);
        let record = WorkloadRecord::pending(intent);
        assert_eq!(record.provider_id, "aether://workloads/swarm-1");
    }

    #[test]
    fn native_kvm_accepts_oci_bundle_and_rejects_secret_bearing_inputs() {
        let mut native = request("native-1");
        native.runtime_class = "aether-kvm".to_string();
        native.runtime_config_json.clear();
        native.image_uri = "oci://ghcr.io/microscaler/aether-kvm-ubuntu:latest".to_string();
        assert!(WorkloadIntent::from_request(native.clone()).is_ok());

        native.image_uri = "oci://user:token@ghcr.io/microscaler/image:latest".to_string();
        assert!(WorkloadIntent::from_request(native.clone()).is_err());

        native.image_uri = "oci://ghcr.io/microscaler/image:latest".to_string();
        native.runtime_config_json = br#"{"cloud_init_password":"secret"}"#.to_vec();
        assert!(WorkloadIntent::from_request(native).is_err());
    }

    #[test]
    fn native_kvm_rejects_ambiguous_image_references_at_the_api_boundary() {
        let mut native = request("native-1");
        native.runtime_class = "aether-kvm".to_string();
        native.runtime_config_json.clear();

        for image_uri in [
            "ghcr.io/microscaler/aether-kvm-ubuntu:latest",
            "docker://ghcr.io/microscaler/aether-kvm-ubuntu:latest",
            "relative/rootfs.qcow2",
            "oci://ghcr.io",
            "iscsi://portal-only",
        ] {
            native.image_uri = image_uri.to_string();
            assert!(
                WorkloadIntent::from_request(native.clone()).is_err(),
                "accepted unsupported native image reference {image_uri}"
            );
        }

        for image_uri in [
            "file:///var/lib/aether/images/rootfs.qcow2",
            "/var/lib/aether/images/rootfs.qcow2",
            "iscsi://10.0.11.9:3260/iqn.2025-01.io.microscaler:vm-abc",
        ] {
            native.image_uri = image_uri.to_string();
            assert!(
                WorkloadIntent::from_request(native.clone()).is_ok(),
                "rejected supported native image reference {image_uri}"
            );
        }
    }

    #[tokio::test]
    async fn json_store_survives_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workloads.json");
        let store = JsonWorkloadStore::open(&path).await.unwrap();
        let record =
            WorkloadRecord::pending(WorkloadIntent::from_request(request("swarm-1")).unwrap());
        store.put(record.clone()).await.unwrap();
        drop(store);

        let reopened = JsonWorkloadStore::open(&path).await.unwrap();
        assert_eq!(reopened.get("swarm-1").await.unwrap(), Some(record));
    }

    #[tokio::test]
    async fn failed_json_commit_does_not_mutate_in_memory_state() {
        let dir = tempfile::tempdir().unwrap();
        let blocked_parent = dir.path().join("not-a-directory");
        tokio::fs::write(&blocked_parent, b"blocker").await.unwrap();
        let store = JsonWorkloadStore {
            path: blocked_parent.join("workloads.json"),
            records: Mutex::new(HashMap::new()),
        };
        let record =
            WorkloadRecord::pending(WorkloadIntent::from_request(request("swarm-1")).unwrap());

        assert!(store.put(record).await.is_err());
        assert!(store.get("swarm-1").await.unwrap().is_none());
    }

    #[test]
    fn rejects_invalid_resources_and_missing_runtime() {
        let mut invalid = request("swarm-1");
        invalid.cpu_limit = 0;
        assert!(WorkloadIntent::from_request(invalid).is_err());

        let mut invalid = request("swarm-1");
        invalid.runtime_class.clear();
        assert!(WorkloadIntent::from_request(invalid).is_err());
    }

    #[test]
    fn rejects_secret_runtime_fields_before_persistence() {
        let mut invalid = request("swarm-1");
        invalid.runtime_config_json = br#"{"workspace_github_token":"secret"}"#.to_vec();
        assert!(WorkloadIntent::from_request(invalid).is_err());

        let mut invalid = request("swarm-1");
        invalid.runtime_config_json =
            br#"{"workspace_git_url":"https://token@github.com/microscaler/cylon.git"}"#.to_vec();
        assert!(WorkloadIntent::from_request(invalid).is_err());
    }

    #[tokio::test]
    async fn ensure_is_idempotent_and_delete_uses_runtime_class() {
        let store: Arc<dyn WorkloadStore> = Arc::new(MemoryWorkloadStore::default());
        let placer = Arc::new(FixedPlacer {
            calls: AtomicUsize::new(0),
        });
        let dispatcher = Arc::new(LifecycleDispatcher::default());
        let controller = controller(store, Arc::clone(&placer), Arc::clone(&dispatcher));

        let first = controller.ensure(request("swarm-1")).await.unwrap();
        let second = controller.ensure(request("swarm-1")).await.unwrap();

        assert_eq!(first.phase, WorkloadPhase::Running as i32);
        assert_eq!(first.provider_id, "aether://workloads/swarm-1");
        assert_eq!(second.provider_id, first.provider_id);
        assert_eq!(placer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 1);

        assert!(controller.delete("swarm-1").await.unwrap());
        assert!(!controller.delete("swarm-1").await.unwrap());
        assert_eq!(dispatcher.deletions.load(Ordering::SeqCst), 1);
        assert_eq!(
            dispatcher
                .deleted_runtime_classes
                .lock()
                .unwrap()
                .as_slice(),
            &["cylon-far".to_string()]
        );
    }

    #[tokio::test]
    async fn durable_placement_is_restored_without_a_second_auction() {
        let store: Arc<dyn WorkloadStore> = Arc::new(MemoryWorkloadStore::default());
        let placer = Arc::new(FixedPlacer {
            calls: AtomicUsize::new(0),
        });
        let dispatcher = Arc::new(LifecycleDispatcher::default());
        let first = controller(
            Arc::clone(&store),
            Arc::clone(&placer),
            Arc::clone(&dispatcher),
        );
        first.ensure(request("swarm-1")).await.unwrap();

        // A fresh controller simulates an aggregator restart with an empty
        // in-memory placement ledger and the same durable workload store.
        let restarted = controller(store, Arc::clone(&placer), Arc::clone(&dispatcher));
        let status = restarted.get("swarm-1").await.unwrap();

        assert_eq!(status.active_node_id, "blade-7");
        assert_eq!(placer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 1);
        assert_eq!(dispatcher.observations.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn reconcile_repairs_missing_node_local_registration_idempotently() {
        let store: Arc<dyn WorkloadStore> = Arc::new(MemoryWorkloadStore::default());
        let placer = Arc::new(FixedPlacer {
            calls: AtomicUsize::new(0),
        });
        let dispatcher = Arc::new(LifecycleDispatcher::default());
        let controller = controller(store, placer, Arc::clone(&dispatcher));
        controller.ensure(request("swarm-1")).await.unwrap();
        dispatcher.observation_fails.store(true, Ordering::SeqCst);

        let status = controller.get("swarm-1").await.unwrap();

        assert_eq!(status.phase, WorkloadPhase::Running as i32);
        assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn concurrent_ensure_dispatches_once() {
        let store: Arc<dyn WorkloadStore> = Arc::new(MemoryWorkloadStore::default());
        let placer = Arc::new(FixedPlacer {
            calls: AtomicUsize::new(0),
        });
        let dispatcher = Arc::new(LifecycleDispatcher::default());
        let controller = Arc::new(controller(
            store,
            Arc::clone(&placer),
            Arc::clone(&dispatcher),
        ));
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..8 {
            let controller = Arc::clone(&controller);
            tasks.spawn(async move { controller.ensure(request("swarm-1")).await });
        }
        while let Some(result) = tasks.join_next().await {
            let status = result.unwrap().unwrap();
            assert_eq!(status.provider_id, "aether://workloads/swarm-1");
        }

        assert_eq!(placer.calls.load(Ordering::SeqCst), 1);
        assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn logically_equivalent_runtime_json_is_the_same_intent() {
        let store: Arc<dyn WorkloadStore> = Arc::new(MemoryWorkloadStore::default());
        let placer = Arc::new(FixedPlacer {
            calls: AtomicUsize::new(0),
        });
        let dispatcher = Arc::new(LifecycleDispatcher::default());
        let controller = controller(store, placer, Arc::clone(&dispatcher));
        controller.ensure(request("swarm-1")).await.unwrap();

        let mut reordered = request("swarm-1");
        reordered.runtime_config_json = br#"{
            "workspace_branch":"main",
            "workspace_git_url":"https://github.com/microscaler/cylon.git",
            "workspace_project":"cylon"
        }"#
        .to_vec();
        controller.ensure(reordered).await.unwrap();

        assert_eq!(dispatcher.dispatches.load(Ordering::SeqCst), 1);
    }
}
