use std::fs;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::RootCertStore;

use crate::profile::QuicSettings;
use crate::transport::{build_transport_config, build_wan_transport_config};

/// ALPN protocol identifier for `quic-waypipe`.
pub const ALPN_QUIC_WAYPIPE: &[u8] = b"quic-waypipe/1";

fn ensure_crypto_provider() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
}

fn load_certs(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let file = fs::File::open(path)
        .with_context(|| format!("failed to open certificate PEM {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("failed to parse certificates in {}", path.display()))?;
    if certs.is_empty() {
        return Err(anyhow!("no certificates found in {}", path.display()));
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let file = fs::File::open(path)
        .with_context(|| format!("failed to open private key PEM {}", path.display()))?;
    let mut reader = BufReader::new(file);
    rustls_pemfile::private_key(&mut reader)
        .with_context(|| format!("failed to parse private key in {}", path.display()))?
        .ok_or_else(|| anyhow!("no private key found in {}", path.display()))
}

fn load_root_store(path: &Path) -> Result<RootCertStore> {
    let certs = load_certs(path)?;
    let mut roots = RootCertStore::empty();
    for cert in certs {
        roots
            .add(cert)
            .with_context(|| format!("failed to add certificate from {} to root store", path.display()))?;
    }
    Ok(roots)
}

/// Build a reusable QUIC TLS crypto configuration (`QuicServerConfig`) enforcing mutual TLS
/// against the pinned client certificate.
pub fn build_quic_server_crypto(
    server_cert_pem: &Path,
    server_key_pem: &Path,
    trusted_client_cert_pem: &Path,
) -> Result<Arc<quinn::crypto::rustls::QuicServerConfig>> {
    ensure_crypto_provider();

    let server_certs = load_certs(server_cert_pem)?;
    let server_key = load_private_key(server_key_pem)?;
    let client_roots = load_root_store(trusted_client_cert_pem)?;

    let client_verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(client_roots))
        .build()
        .context("failed to construct WebPkiClientVerifier")?;

    let mut tls_cfg = rustls::ServerConfig::builder()
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(server_certs, server_key)
        .context("failed to build rustls ServerConfig")?;
    tls_cfg.alpn_protocols = vec![ALPN_QUIC_WAYPIPE.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls_cfg)
        .context("failed to build QuicServerConfig")?;
    Ok(Arc::new(quic_crypto))
}

/// Build a `quinn::ServerConfig` from an existing `QuicServerConfig` and `QuicSettings`.
pub fn build_server_config_from_crypto(
    quic_crypto: Arc<quinn::crypto::rustls::QuicServerConfig>,
    quic_settings: &QuicSettings,
) -> Result<quinn::ServerConfig> {
    let transport_cfg = build_transport_config(quic_settings)?;
    let mut server_cfg = quinn::ServerConfig::with_crypto(quic_crypto);
    server_cfg.transport_config(transport_cfg);
    Ok(server_cfg)
}

/// Build a `quinn::ServerConfig` enforcing mutual TLS against the pinned client certificate
/// using the default WAN transport profile.
pub fn build_server_config(
    server_cert_pem: &Path,
    server_key_pem: &Path,
    trusted_client_cert_pem: &Path,
) -> Result<quinn::ServerConfig> {
    build_server_config_with_transport_cfg(
        server_cert_pem,
        server_key_pem,
        trusted_client_cert_pem,
        build_wan_transport_config()?,
    )
}

/// Build a `quinn::ServerConfig` with a specific `QuicSettings` profile.
pub fn build_server_config_with_settings(
    server_cert_pem: &Path,
    server_key_pem: &Path,
    trusted_client_cert_pem: &Path,
    quic_settings: &QuicSettings,
) -> Result<quinn::ServerConfig> {
    build_server_config_with_transport_cfg(
        server_cert_pem,
        server_key_pem,
        trusted_client_cert_pem,
        build_transport_config(quic_settings)?,
    )
}

fn build_server_config_with_transport_cfg(
    server_cert_pem: &Path,
    server_key_pem: &Path,
    trusted_client_cert_pem: &Path,
    transport_cfg: Arc<quinn::TransportConfig>,
) -> Result<quinn::ServerConfig> {
    let quic_crypto =
        build_quic_server_crypto(server_cert_pem, server_key_pem, trusted_client_cert_pem)?;
    let mut server_cfg = quinn::ServerConfig::with_crypto(quic_crypto);
    server_cfg.transport_config(transport_cfg);
    Ok(server_cfg)
}

/// Build a `quinn::ClientConfig` enforcing mutual TLS against the pinned server certificate
/// using the default WAN transport profile.
pub fn build_client_config(
    client_cert_pem: &Path,
    client_key_pem: &Path,
    trusted_server_cert_pem: &Path,
) -> Result<quinn::ClientConfig> {
    build_client_config_with_transport_cfg(
        client_cert_pem,
        client_key_pem,
        trusted_server_cert_pem,
        build_wan_transport_config()?,
    )
}

/// Build a `quinn::ClientConfig` with a specific `QuicSettings` profile.
pub fn build_client_config_with_settings(
    client_cert_pem: &Path,
    client_key_pem: &Path,
    trusted_server_cert_pem: &Path,
    quic_settings: &QuicSettings,
) -> Result<quinn::ClientConfig> {
    build_client_config_with_transport_cfg(
        client_cert_pem,
        client_key_pem,
        trusted_server_cert_pem,
        build_transport_config(quic_settings)?,
    )
}

fn build_client_config_with_transport_cfg(
    client_cert_pem: &Path,
    client_key_pem: &Path,
    trusted_server_cert_pem: &Path,
    transport_cfg: Arc<quinn::TransportConfig>,
) -> Result<quinn::ClientConfig> {
    ensure_crypto_provider();

    let client_certs = load_certs(client_cert_pem)?;
    let client_key = load_private_key(client_key_pem)?;
    let server_roots = load_root_store(trusted_server_cert_pem)?;

    let mut tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(server_roots)
        .with_client_auth_cert(client_certs, client_key)
        .context("failed to build rustls ClientConfig")?;
    tls_cfg.alpn_protocols = vec![ALPN_QUIC_WAYPIPE.to_vec()];

    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(tls_cfg)
        .context("failed to build QuicClientConfig")?;
    let mut client_cfg = quinn::ClientConfig::new(Arc::new(quic_crypto));
    client_cfg.transport_config(transport_cfg);
    Ok(client_cfg)
}
