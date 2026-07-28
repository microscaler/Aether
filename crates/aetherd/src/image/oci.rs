//! Streaming OCI distribution and extraction for KVM image bundles.

use flate2::read::GzDecoder;
use oci_client::client::{ClientConfig, ClientProtocol};
use oci_client::manifest::{IMAGE_LAYER_GZIP_MEDIA_TYPE, IMAGE_LAYER_MEDIA_TYPE};
use oci_client::secrets::RegistryAuth;
use oci_client::{Client, Reference};
use std::fs::File;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use super::KvmImageError;

const DOCKER_LAYER_GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
const BUNDLE_FILES: [&str; 4] = ["image.json", "rootfs.qcow2", "vmlinuz", "initrd.img"];

pub(super) async fn materialize_bundle(
    raw_reference: &str,
    cache_dir: &Path,
) -> Result<PathBuf, KvmImageError> {
    if raw_reference.trim().is_empty() {
        return Err(KvmImageError::Invalid(
            "OCI reference must not be empty".to_string(),
        ));
    }
    let reference: Reference = raw_reference
        .parse()
        .map_err(|error| KvmImageError::Invalid(format!("invalid OCI reference: {error}")))?;
    tokio::fs::create_dir_all(cache_dir).await?;
    let client = Client::new(client_config(&reference));
    let auth = registry_auth()?;
    let (manifest, digest) = client
        .pull_image_manifest(&reference, &auth)
        .await
        .map_err(|error| KvmImageError::Oci(error.to_string()))?;
    let digest_dir = digest_directory(cache_dir, &digest)?;
    if bundle_is_complete(&digest_dir) {
        return Ok(digest_dir);
    }

    let staging = tempfile::Builder::new()
        .prefix(".aether-kvm-")
        .tempdir_in(cache_dir)?;
    for (index, layer) in manifest.layers.iter().enumerate() {
        let layer_path = staging.path().join(format!("layer-{index}"));
        let layer_file = tokio::fs::File::create(&layer_path).await?;
        client
            .pull_blob(&reference, layer, layer_file)
            .await
            .map_err(|error| KvmImageError::Oci(error.to_string()))?;
        let media_type = layer.media_type.clone();
        let destination = staging.path().to_path_buf();
        let extraction_layer = layer_path.clone();
        tokio::task::spawn_blocking(move || {
            extract_bundle_layer(&extraction_layer, &destination, &media_type)
        })
        .await
        .map_err(|error| KvmImageError::Oci(format!("layer extraction task failed: {error}")))??;
        tokio::fs::remove_file(layer_path).await?;
    }
    if !bundle_is_complete(staging.path()) {
        return Err(KvmImageError::Invalid(
            "OCI image does not contain the complete Aether KVM bundle".to_string(),
        ));
    }
    match std::fs::rename(staging.path(), &digest_dir) {
        Ok(()) => Ok(digest_dir),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            if bundle_is_complete(&digest_dir) {
                Ok(digest_dir)
            } else {
                Err(error.into())
            }
        }
        Err(error) => Err(error.into()),
    }
}

fn client_config(reference: &Reference) -> ClientConfig {
    let mut config = ClientConfig::default();
    let insecure_registries = std::env::var("AETHER_OCI_INSECURE_REGISTRIES").ok();
    if registry_uses_plain_http(reference.registry(), insecure_registries.as_deref()) {
        config.protocol = ClientProtocol::Http;
    }
    config
}

fn registry_uses_plain_http(registry: &str, insecure_registries: Option<&str>) -> bool {
    let host = if let Some(ipv6) = registry.strip_prefix('[') {
        ipv6.split_once(']').map_or(registry, |(host, _)| host)
    } else {
        registry.split_once(':').map_or(registry, |(host, _)| host)
    };
    if matches!(host, "127.0.0.1" | "::1" | "localhost") {
        return true;
    }

    insecure_registries.is_some_and(|allowlist| {
        allowlist
            .split(',')
            .map(str::trim)
            .any(|allowed| !allowed.is_empty() && allowed == registry)
    })
}

fn registry_auth() -> Result<RegistryAuth, KvmImageError> {
    let username = std::env::var("AETHER_OCI_USERNAME")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let password_file = std::env::var_os("AETHER_OCI_PASSWORD_FILE").map(PathBuf::from);
    match (username, password_file) {
        (None, None) => Ok(RegistryAuth::Anonymous),
        (Some(username), Some(path)) => {
            let password = std::fs::read_to_string(&path).map_err(|error| {
                KvmImageError::Invalid(format!(
                    "read AETHER_OCI_PASSWORD_FILE {}: {error}",
                    path.display()
                ))
            })?;
            let password = password.trim().to_string();
            if password.is_empty() {
                return Err(KvmImageError::Invalid(
                    "AETHER_OCI_PASSWORD_FILE is empty".to_string(),
                ));
            }
            Ok(RegistryAuth::Basic(username, password))
        }
        _ => Err(KvmImageError::Invalid(
            "AETHER_OCI_USERNAME and AETHER_OCI_PASSWORD_FILE must be set together".to_string(),
        )),
    }
}

fn digest_directory(cache_dir: &Path, digest: &str) -> Result<PathBuf, KvmImageError> {
    let value = digest.strip_prefix("sha256:").ok_or_else(|| {
        KvmImageError::Invalid(format!("unsupported OCI manifest digest: {digest}"))
    })?;
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(KvmImageError::Invalid(format!(
            "invalid OCI manifest digest: {digest}"
        )));
    }
    Ok(cache_dir.join(format!("sha256-{value}")))
}

fn bundle_is_complete(directory: &Path) -> bool {
    BUNDLE_FILES
        .iter()
        .all(|name| directory.join(name).is_file())
}

fn extract_bundle_layer(
    layer_path: &Path,
    destination: &Path,
    media_type: &str,
) -> Result<(), KvmImageError> {
    let file = File::open(layer_path)?;
    match media_type {
        IMAGE_LAYER_GZIP_MEDIA_TYPE | DOCKER_LAYER_GZIP => {
            extract_archive(GzDecoder::new(file), destination)
        }
        IMAGE_LAYER_MEDIA_TYPE => extract_archive(file, destination),
        other => Err(KvmImageError::Invalid(format!(
            "unsupported OCI layer media type: {other}"
        ))),
    }
}

fn extract_archive(reader: impl Read, destination: &Path) -> Result<(), KvmImageError> {
    let mut archive = tar::Archive::new(reader);
    for entry in archive.entries()? {
        let mut entry = entry?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry.path()?;
        let Some(name) = bundle_file_name(&path) else {
            continue;
        };
        entry.unpack(destination.join(name))?;
    }
    Ok(())
}

fn bundle_file_name(path: &Path) -> Option<&str> {
    let components: Vec<_> = path
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .collect();
    let [Component::Normal(name)] = components.as_slice() else {
        return None;
    };
    let name = name.to_str()?;
    BUNDLE_FILES.contains(&name).then_some(name)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;

    #[test]
    fn extracts_only_fixed_contract_files() {
        let directory = tempfile::tempdir().unwrap();
        let layer = directory.path().join("layer.tar.gz");
        let file = File::create(&layer).unwrap();
        let encoder = GzEncoder::new(file, Compression::default());
        let mut archive = tar::Builder::new(encoder);
        let mut header = tar::Header::new_gnu();
        header.set_size(4);
        header.set_mode(0o644);
        header.set_cksum();
        archive
            .append_data(&mut header, "rootfs.qcow2", &b"disk"[..])
            .unwrap();
        let mut ignored = tar::Header::new_gnu();
        ignored.set_size(6);
        ignored.set_mode(0o644);
        ignored.set_cksum();
        archive
            .append_data(&mut ignored, "etc/passwd", &b"ignore"[..])
            .unwrap();
        archive.into_inner().unwrap().finish().unwrap();

        let output = directory.path().join("output");
        std::fs::create_dir(&output).unwrap();
        extract_bundle_layer(&layer, &output, IMAGE_LAYER_GZIP_MEDIA_TYPE).unwrap();
        assert_eq!(std::fs::read(output.join("rootfs.qcow2")).unwrap(), b"disk");
        assert!(!output.join("etc/passwd").exists());
    }

    #[test]
    fn validates_sha256_cache_component() {
        let digest = format!("sha256:{}", "a".repeat(64));
        let path = digest_directory(Path::new("/cache"), &digest).unwrap();
        assert!(path.ends_with(format!("sha256-{}", "a".repeat(64))));
        assert!(digest_directory(Path::new("/cache"), "sha256:../escape").is_err());
    }

    #[test]
    fn plain_http_requires_loopback_or_an_exact_allowlist_match() {
        assert!(registry_uses_plain_http("127.0.0.1:5001", None));
        assert!(registry_uses_plain_http("[::1]:5001", None));
        assert!(registry_uses_plain_http("localhost:5001", None));
        assert!(!registry_uses_plain_http("127.0.0.1.example:5001", None));
        assert!(!registry_uses_plain_http("registry.internal:5001", None));
        assert!(registry_uses_plain_http(
            "registry.internal:5001",
            Some("mirror.local:5001, registry.internal:5001")
        ));
        assert!(!registry_uses_plain_http(
            "registry.internal:5001",
            Some("not-registry.internal:5001")
        ));
    }
}
