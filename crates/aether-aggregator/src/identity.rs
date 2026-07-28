// Enforce JSF rules and safety lints
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::panic)]

//! Workload network identity.
//!
//! Aether owns the VM's stable **MAC address**; DCops (NetBox IPAM + the DHCP
//! controller) resolves the IP from that MAC. Preserving the MAC across a
//! recovery is exactly what lets a recovered VM keep its DHCP-assigned IP, its
//! DNS record, and its L2 identity. IP allocation is intentionally *not* Aether's
//! concern.
//!
//! The production [`NetworkIdentityProvider`] will register the MAC with DCops
//! (declaring a `NetBoxIPAddress` claim keyed by the MAC); [`LocalMacAllocator`]
//! is the dependency-free dev/default that just derives a stable MAC locally.

use async_trait::async_trait;
use std::path::PathBuf;

/// Reserves a stable MAC address for a workload.
#[async_trait]
pub trait NetworkIdentityProvider: Send + Sync {
    /// Reserve (or look up) the MAC for `workload_uuid`. Must be **idempotent**:
    /// the same workload always resolves to the same MAC, so recovery replays
    /// the original identity rather than minting a new one.
    async fn reserve_mac(&self, workload_uuid: &str) -> Result<String, String>;
}

/// Deterministic, stateless MAC allocator for development / no-DCops setups.
///
/// Derives a stable locally-administered unicast MAC from the workload uuid
/// under the QEMU `52:54:00` OUI, so the same workload always maps to the same
/// address without any external coordination or persisted state.
pub struct LocalMacAllocator;

#[async_trait]
impl NetworkIdentityProvider for LocalMacAllocator {
    async fn reserve_mac(&self, workload_uuid: &str) -> Result<String, String> {
        Ok(local_mac_from_uuid(workload_uuid))
    }
}

/// Derive a stable `52:54:00:xx:xx:xx` MAC from an arbitrary id using FNV-1a.
fn local_mac_from_uuid(workload_uuid: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5; // FNV-1a 32-bit offset basis
    for byte in workload_uuid.as_bytes() {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193); // FNV-1a 32-bit prime
    }
    format!(
        "52:54:00:{:02x}:{:02x}:{:02x}",
        (hash >> 16) & 0xff,
        (hash >> 8) & 0xff,
        hash & 0xff
    )
}

/// Static config for the DCops-backed identity provider: which tenant and DHCP
/// pool a workload's IP reservation belongs to, and where the CR lives.
///
/// These map straight onto the reference fields of the DCops `NetBoxIPAddress`
/// CRD (`tenant`, `ipRange`, `namespace`). Aether owns the MAC; DCops resolves
/// the IP from it via NetBox IPAM + the DHCP (Kea) controller.
#[derive(Debug, Clone)]
pub struct DcopsIpamConfig {
    /// Namespace the `NetBoxIPAddress` (and the referenced tenant/range) lives in.
    pub namespace: String,
    /// Name of the `NetBoxTenant` CR the reservation is scoped to.
    pub tenant: String,
    /// Name of the `NetBoxIPRange` CR (the DHCP pool) to allocate from.
    pub ip_range: String,
}

impl DcopsIpamConfig {
    /// The DCops CRD API group. Fixed for the microscaler DCops controllers.
    pub const API_GROUP: &'static str = "dcops.microscaler.io";
    /// The DCops CRD API version.
    pub const API_VERSION: &'static str = "dcops.microscaler.io/v1alpha1";

    /// Create a config from the tenant/range/namespace triple.
    pub fn new(
        namespace: impl Into<String>,
        tenant: impl Into<String>,
        ip_range: impl Into<String>,
    ) -> Self {
        Self {
            namespace: namespace.into(),
            tenant: tenant.into(),
            ip_range: ip_range.into(),
        }
    }
}

/// A declarative request for DCops to reserve an IP for a workload's MAC.
///
/// Rendered as a DCops `NetBoxIPAddress` custom resource with `status: dhcp`, a
/// `macAddress`, and an `ipRange` reference but **no** `address`: Aether asserts
/// the MAC and the pool, and DCops (NetBox IPAM + Kea) owns the actual IP. The
/// resource name is derived deterministically from the workload uuid, so
/// publishing the same workload again converges on the same object (idempotent).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetBoxIpClaim {
    /// Workload this reservation belongs to.
    pub workload_uuid: String,
    /// The stable MAC DCops keys the reservation on.
    pub mac_address: String,
    /// Tenant / range / namespace the reservation is scoped to.
    pub namespace: String,
    /// `NetBoxTenant` name.
    pub tenant: String,
    /// `NetBoxIPRange` (DHCP pool) name.
    pub ip_range: String,
}

impl NetBoxIpClaim {
    /// Build a claim for `workload_uuid` + `mac_address` under `config`.
    pub fn new(workload_uuid: &str, mac_address: &str, config: &DcopsIpamConfig) -> Self {
        Self {
            workload_uuid: workload_uuid.to_string(),
            mac_address: mac_address.to_string(),
            namespace: config.namespace.clone(),
            tenant: config.tenant.clone(),
            ip_range: config.ip_range.clone(),
        }
    }

    /// Deterministic, DNS-1123-safe `metadata.name` for the CR (`aether-<uuid>`),
    /// so repeated publishes of the same workload address the same object.
    pub fn resource_name(&self) -> String {
        let sanitized: String = self
            .workload_uuid
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        // Collapse to a bounded, single-dash form and trim edges so the name is
        // always a valid Kubernetes object name.
        let trimmed = sanitized.trim_matches('-');
        let mut name = format!("aether-{trimmed}");
        name.truncate(253);
        name.trim_end_matches('-').to_string()
    }

    /// Render the claim as a `NetBoxIPAddress` manifest (valid YAML).
    ///
    /// Hand-rendered rather than pulled through a YAML crate to keep the
    /// aggregator dependency-light; the schema is small and fixed. String
    /// scalars are double-quoted and escaped so values like the colon-laden MAC
    /// never trip YAML's parser.
    pub fn to_manifest_yaml(&self) -> String {
        let name = self.resource_name();
        format!(
            "apiVersion: {api_version}\n\
             kind: NetBoxIPAddress\n\
             metadata:\n\
             \x20 name: {name}\n\
             \x20 namespace: {ns}\n\
             \x20 labels:\n\
             \x20   app.kubernetes.io/managed-by: aether\n\
             \x20   aether.microscaler.io/workload-uuid: {uuid_label}\n\
             spec:\n\
             \x20 status: dhcp\n\
             \x20 macAddress: {mac}\n\
             \x20 ipRange:\n\
             \x20   apiGroup: {group}\n\
             \x20   kind: NetBoxIPRange\n\
             \x20   name: {range}\n\
             \x20   namespace: {ns}\n\
             \x20 tenant:\n\
             \x20   apiGroup: {group}\n\
             \x20   kind: NetBoxTenant\n\
             \x20   name: {tenant}\n\
             \x20   namespace: {ns}\n\
             \x20 description: {desc}\n",
            api_version = DcopsIpamConfig::API_VERSION,
            group = DcopsIpamConfig::API_GROUP,
            name = yaml_scalar(&name),
            ns = yaml_scalar(&self.namespace),
            uuid_label = yaml_scalar(&self.workload_uuid),
            mac = yaml_scalar(&self.mac_address),
            range = yaml_scalar(&self.ip_range),
            tenant = yaml_scalar(&self.tenant),
            desc = yaml_scalar(&format!(
                "Aether-managed DHCP reservation for workload {}",
                self.workload_uuid
            )),
        )
    }
}

/// Double-quote and escape a string so it is always a safe YAML scalar.
fn yaml_scalar(value: &str) -> String {
    let escaped = value.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

/// Publishes a [`NetBoxIpClaim`] to DCops. The transport (a git-backed manifest,
/// a live `kube` apply, ...) is abstracted so the identity provider is fully
/// unit-testable and the concrete backend is swappable.
#[async_trait]
pub trait IpamClaimPublisher: Send + Sync {
    /// Publish (create or converge) the reservation described by `claim`. Must be
    /// **idempotent** for a given workload — recovery republishes the same claim.
    async fn publish(&self, claim: &NetBoxIpClaim) -> Result<(), String>;
}

/// Production identity provider: derives the workload's stable MAC and declares
/// a matching `NetBoxIPAddress` claim to DCops before returning it.
///
/// The MAC is still derived locally and deterministically (see
/// [`local_mac_from_uuid`]), so recovery replays the exact identity with no
/// read-back; the added step is asserting that identity to DCops so the IP,
/// DNS, and L2 reservation follow the VM to its new node.
pub struct DcopsNetworkIdentityProvider<P: IpamClaimPublisher> {
    config: DcopsIpamConfig,
    publisher: P,
}

impl<P: IpamClaimPublisher> DcopsNetworkIdentityProvider<P> {
    /// Create a provider over `config` and a claim `publisher`.
    pub fn new(config: DcopsIpamConfig, publisher: P) -> Self {
        Self { config, publisher }
    }
}

#[async_trait]
impl<P: IpamClaimPublisher> NetworkIdentityProvider for DcopsNetworkIdentityProvider<P> {
    async fn reserve_mac(&self, workload_uuid: &str) -> Result<String, String> {
        let mac = local_mac_from_uuid(workload_uuid);
        let claim = NetBoxIpClaim::new(workload_uuid, &mac, &self.config);
        // Declare the reservation before the VM is placed. A publish failure
        // fails placement loudly: launching a VM whose IP reservation was never
        // declared would defeat the whole point of preserving its identity.
        self.publisher.publish(&claim).await?;
        Ok(mac)
    }
}

/// GitOps-idiomatic [`IpamClaimPublisher`]: writes each claim as a
/// `NetBoxIPAddress` manifest under a directory (typically a git working tree
/// that Flux/Argo reconciles). The filename is derived from the deterministic
/// resource name, so republishing a workload overwrites its own manifest in
/// place rather than accumulating duplicates.
pub struct ManifestClaimPublisher {
    dir: PathBuf,
}

impl ManifestClaimPublisher {
    /// Create a publisher that writes manifests into `dir`.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }
}

#[async_trait]
impl IpamClaimPublisher for ManifestClaimPublisher {
    async fn publish(&self, claim: &NetBoxIpClaim) -> Result<(), String> {
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|e| format!("creating manifest dir {}: {e}", self.dir.display()))?;
        let path = self.dir.join(format!("{}.yaml", claim.resource_name()));
        tokio::fs::write(&path, claim.to_manifest_yaml())
            .await
            .map_err(|e| format!("writing claim manifest {}: {e}", path.display()))?;
        log::info!(
            "Published NetBoxIPAddress claim for workload {} (mac {}) -> {}",
            claim.workload_uuid,
            claim.mac_address,
            path.display()
        );
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn mac_is_stable_and_well_formed() {
        let a = local_mac_from_uuid("workload-1");
        let b = local_mac_from_uuid("workload-1");
        assert_eq!(a, b, "same uuid must yield the same MAC");
        assert!(a.starts_with("52:54:00:"), "uses the QEMU LAA OUI: {a}");
        assert_eq!(a.len(), 17, "must be xx:xx:xx:xx:xx:xx form: {a}");
    }

    #[test]
    fn distinct_uuids_generally_differ() {
        assert_ne!(
            local_mac_from_uuid("workload-1"),
            local_mac_from_uuid("workload-2")
        );
    }

    #[tokio::test]
    async fn allocator_is_idempotent() {
        let alloc = LocalMacAllocator;
        let first = alloc.reserve_mac("w1").await.unwrap();
        let second = alloc.reserve_mac("w1").await.unwrap();
        assert_eq!(first, second);
    }

    // ---- DCops-backed provider ------------------------------------------------

    use std::sync::Mutex;

    /// Records the claims it is asked to publish, so tests can assert on them.
    #[derive(Default)]
    struct RecordingPublisher {
        published: Mutex<Vec<NetBoxIpClaim>>,
        fail: bool,
    }

    #[async_trait]
    impl IpamClaimPublisher for RecordingPublisher {
        async fn publish(&self, claim: &NetBoxIpClaim) -> Result<(), String> {
            if self.fail {
                return Err("publish boom".to_string());
            }
            self.published.lock().unwrap().push(claim.clone());
            Ok(())
        }
    }

    fn test_config() -> DcopsIpamConfig {
        DcopsIpamConfig::new("dcops", "datacenter-tenant", "dhcp-pool-range")
    }

    #[test]
    fn resource_name_is_dns_safe_and_deterministic() {
        let claim = NetBoxIpClaim::new("Workload_ABC/123", "52:54:00:00:00:01", &test_config());
        let name = claim.resource_name();
        assert_eq!(name, "aether-workload-abc-123");
        assert!(name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
        // Stable across calls.
        assert_eq!(name, claim.resource_name());
    }

    #[test]
    fn manifest_renders_expected_netbox_ip_address() {
        let claim = NetBoxIpClaim::new("w1", "52:54:00:ab:cd:ef", &test_config());
        let yaml = claim.to_manifest_yaml();
        assert!(yaml.contains("apiVersion: dcops.microscaler.io/v1alpha1"));
        assert!(yaml.contains("kind: NetBoxIPAddress"));
        assert!(yaml.contains("name: \"aether-w1\""));
        assert!(yaml.contains("namespace: \"dcops\""));
        assert!(yaml.contains("status: dhcp"));
        // MAC is quoted so the colons don't confuse the YAML parser.
        assert!(yaml.contains("macAddress: \"52:54:00:ab:cd:ef\""));
        assert!(yaml.contains("kind: NetBoxIPRange"));
        assert!(yaml.contains("name: \"dhcp-pool-range\""));
        assert!(yaml.contains("kind: NetBoxTenant"));
        assert!(yaml.contains("name: \"datacenter-tenant\""));
        // Crucially: no `address:` — DCops/Kea own the IP, Aether only asserts the MAC.
        assert!(
            !yaml.contains("\n  address:"),
            "Aether must not pin an address: {yaml}"
        );
    }

    #[tokio::test]
    async fn provider_publishes_claim_and_returns_stable_mac() {
        let publisher = RecordingPublisher::default();
        let provider = DcopsNetworkIdentityProvider::new(test_config(), publisher);

        let mac = provider.reserve_mac("w1").await.unwrap();
        // Same MAC the local allocator would derive — recovery replays identity.
        assert_eq!(mac, local_mac_from_uuid("w1"));

        let published = provider.publisher.published.lock().unwrap();
        assert_eq!(published.len(), 1, "one claim published");
        assert_eq!(published[0].workload_uuid, "w1");
        assert_eq!(published[0].mac_address, mac);
        assert_eq!(published[0].ip_range, "dhcp-pool-range");
        assert_eq!(published[0].tenant, "datacenter-tenant");
    }

    #[tokio::test]
    async fn provider_propagates_publish_failure() {
        let provider = DcopsNetworkIdentityProvider::new(
            test_config(),
            RecordingPublisher {
                fail: true,
                ..Default::default()
            },
        );
        let err = provider.reserve_mac("w1").await.unwrap_err();
        assert!(
            err.contains("publish boom"),
            "publish failure must fail placement: {err}"
        );
    }

    #[tokio::test]
    async fn manifest_publisher_writes_deterministic_file() {
        let dir = std::env::temp_dir().join(format!("aether-ipam-test-{}", std::process::id()));
        let publisher = ManifestClaimPublisher::new(&dir);
        let claim = NetBoxIpClaim::new("w1", "52:54:00:ab:cd:ef", &test_config());

        publisher.publish(&claim).await.unwrap();
        // Republishing overwrites the same file (idempotent), not a second one.
        publisher.publish(&claim).await.unwrap();

        let path = dir.join("aether-w1.yaml");
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("kind: NetBoxIPAddress"));
        assert!(contents.contains("macAddress: \"52:54:00:ab:cd:ef\""));
        let entries = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(entries, 1, "one manifest per workload");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
