use tonic::transport::{Certificate, ClientTlsConfig, Identity, ServerTlsConfig};

/// Server and client halves of one process's mTLS identity.
pub struct RuntimeTlsConfig {
    /// TLS used by the process's gRPC server.
    pub server: ServerTlsConfig,
    /// TLS used for outbound gRPC calls.
    pub client: ClientTlsConfig,
}

/// Creates a server TLS configuration enforcing mTLS.
/// Rejects any connection without a client certificate signed by the provided CA.
pub fn create_server_tls_config(
    ca_cert_pem: &[u8],
    server_cert_pem: &[u8],
    server_key_pem: &[u8],
) -> ServerTlsConfig {
    let client_ca = Certificate::from_pem(ca_cert_pem);
    let identity = Identity::from_pem(server_cert_pem, server_key_pem);
    ServerTlsConfig::new()
        .identity(identity)
        .client_ca_root(client_ca)
}

/// Creates a client TLS configuration for mTLS connection.
/// Configures client identity and CA certificate for server verification.
pub fn create_client_tls_config(
    ca_cert_pem: &[u8],
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
    domain_name: &str,
) -> ClientTlsConfig {
    let server_ca = Certificate::from_pem(ca_cert_pem);
    let identity = Identity::from_pem(client_cert_pem, client_key_pem);
    ClientTlsConfig::new()
        .ca_certificate(server_ca)
        .identity(identity)
        .domain_name(domain_name)
}

/// Loads a PEM-formatted certificate or private key from the given file path.
pub fn load_pem<P: AsRef<std::path::Path>>(path: P) -> Result<Vec<u8>, std::io::Error> {
    std::fs::read(path)
}

/// Load a deployable mTLS identity from dedicated Aether certificate files.
///
/// If none of the five path variables is set, returns `None` so a caller can
/// select an explicit local-development policy. If any is set, all are required;
/// partial TLS configuration is rejected instead of silently falling back to an
/// unrelated CA.
pub fn load_runtime_mtls(
    client_server_name_env: &str,
    default_client_server_name: &str,
) -> Result<Option<RuntimeTlsConfig>, String> {
    const PATH_VARIABLES: [&str; 5] = [
        "AETHER_CA_CERT_PATH",
        "AETHER_SERVER_CERT_PATH",
        "AETHER_SERVER_KEY_PATH",
        "AETHER_CLIENT_CERT_PATH",
        "AETHER_CLIENT_KEY_PATH",
    ];
    if PATH_VARIABLES
        .iter()
        .all(|name| std::env::var_os(name).is_none())
    {
        return Ok(None);
    }

    let ca = read_required_env_file(PATH_VARIABLES[0])?;
    let server_cert = read_required_env_file(PATH_VARIABLES[1])?;
    let server_key = read_required_env_file(PATH_VARIABLES[2])?;
    let client_cert = read_required_env_file(PATH_VARIABLES[3])?;
    let client_key = read_required_env_file(PATH_VARIABLES[4])?;
    let client_server_name = std::env::var(client_server_name_env)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| default_client_server_name.to_string());

    Ok(Some(RuntimeTlsConfig {
        server: create_server_tls_config(&ca, &server_cert, &server_key),
        client: create_client_tls_config(&ca, &client_cert, &client_key, &client_server_name),
    }))
}

fn read_required_env_file(name: &str) -> Result<Vec<u8>, String> {
    let path = std::env::var(name)
        .ok()
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("{name} is required when Aether mTLS is configured"))?;
    std::fs::read(&path).map_err(|error| format!("failed to read {name} at {path}: {error}"))
}

/// Dynamic test helper module for generating self-signed certificates.
pub mod test_pki {
    use rcgen::{CertificateParams, DnType, IsCa, Issuer, KeyPair, SanType};

    /// Struct containing generated PEM certificates and keys.
    pub struct GeneratedCreds {
        /// CA Certificate PEM
        pub ca_cert: Vec<u8>,
        /// Server Certificate PEM
        pub server_cert: Vec<u8>,
        /// Server Key PEM
        pub server_key: Vec<u8>,
        /// Client Certificate PEM
        pub client_cert: Vec<u8>,
        /// Client Key PEM
        pub client_key: Vec<u8>,
    }

    /// Generates certificates and keys for testing mTLS connections.
    /// Returns credentials as PEM bytes.
    pub fn generate_test_creds() -> Result<GeneratedCreds, Box<dyn std::error::Error>> {
        // Generate CA key and params
        let ca_keypair = KeyPair::generate()?;
        let mut ca_params = CertificateParams::default();
        ca_params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Aether Test CA");
        let ca_cert = ca_params.self_signed(&ca_keypair)?;
        let ca_cert_pem = ca_cert.pem().into_bytes();

        // Generate server key and params
        let server_keypair = KeyPair::generate()?;
        let mut server_params = CertificateParams::default();
        server_params
            .distinguished_name
            .push(DnType::CommonName, "localhost");
        server_params
            .subject_alt_names
            .push(SanType::DnsName("localhost".try_into()?));
        server_params
            .subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse()?));
        let ca_issuer = Issuer::new(ca_params.clone(), &ca_keypair);
        let server_cert = server_params.signed_by(&server_keypair, &ca_issuer)?;
        let server_cert_pem = server_cert.pem().into_bytes();
        let server_key_pem = server_keypair.serialize_pem().into_bytes();

        // Generate client key and params
        let client_keypair = KeyPair::generate()?;
        let mut client_params = CertificateParams::default();
        client_params
            .distinguished_name
            .push(DnType::CommonName, "aetherd-client");
        let client_cert = client_params.signed_by(&client_keypair, &ca_issuer)?;
        let client_cert_pem = client_cert.pem().into_bytes();
        let client_key_pem = client_keypair.serialize_pem().into_bytes();

        Ok(GeneratedCreds {
            ca_cert: ca_cert_pem,
            server_cert: server_cert_pem,
            server_key: server_key_pem,
            client_cert: client_cert_pem,
            client_key: client_key_pem,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn test_mtls_configs_generation() {
        let creds = test_pki::generate_test_creds().unwrap();

        // Create server TLS config
        let _server_config =
            create_server_tls_config(&creds.ca_cert, &creds.server_cert, &creds.server_key);
        // We can't easily inspect the internal fields, but compiling/building confirms it's valid.

        // Create client TLS config
        let _client_config = create_client_tls_config(
            &creds.ca_cert,
            &creds.client_cert,
            &creds.client_key,
            "localhost",
        );
    }

    #[test]
    fn test_load_pem_success() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("test_cert.pem");
        std::fs::write(&file_path, b"test PEM content").unwrap();

        let content = load_pem(&file_path).unwrap();
        assert_eq!(content, b"test PEM content");
    }

    #[test]
    fn test_load_pem_nonexistent() {
        let res = load_pem("nonexistent_file_path.pem");
        assert!(res.is_err());
    }
}
