use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use quic_waypipe_core::config::{
    CLIENT_CERT_FILENAME, CLIENT_KEY_FILENAME, SERVER_CERT_FILENAME, SERVER_KEY_FILENAME,
};
use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, PKCS_ED25519,
};

/// Paths to the generated server and client PEM credential files.
#[derive(Debug, Clone)]
pub struct GeneratedCerts {
    pub server_cert: PathBuf,
    pub server_key: PathBuf,
    pub client_cert: PathBuf,
    pub client_key: PathBuf,
}

/// Generate self-signed Ed25519 certificates and private keys for mTLS pinning.
pub fn generate_keypair_files(out_dir: &Path, server_name: &str) -> Result<GeneratedCerts> {
    generate_keypair_files_with_sans(out_dir, server_name, &[])
}

/// Generate self-signed Ed25519 certificates and private keys for mTLS pinning, including
/// additional SAN entries (such as remote hostnames or IP addresses) on the server certificate.
pub fn generate_keypair_files_with_sans(
    out_dir: &Path,
    server_name: &str,
    extra_sans: &[String],
) -> Result<GeneratedCerts> {
    fs::create_dir_all(out_dir)
        .with_context(|| format!("failed to create certificate directory {}", out_dir.display()))?;

    let mut server_sans = vec![
        server_name.to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    for san in extra_sans {
        let trimmed = san.trim();
        if !trimmed.is_empty() {
            server_sans.push(trimmed.to_string());
        }
    }
    server_sans.sort();
    server_sans.dedup();

    let server_key_pair =
        KeyPair::generate_for(&PKCS_ED25519).context("failed to generate server Ed25519 key")?;
    let mut server_params =
        CertificateParams::new(server_sans).context("failed to build server cert params")?;
    let mut server_dn = DistinguishedName::new();
    server_dn.push(DnType::CommonName, server_name);
    server_params.distinguished_name = server_dn;
    server_params.is_ca = IsCa::NoCa;
    server_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    server_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let server_cert = server_params
        .self_signed(&server_key_pair)
        .context("failed to self-sign server certificate")?;

    let client_key_pair =
        KeyPair::generate_for(&PKCS_ED25519).context("failed to generate client Ed25519 key")?;
    let mut client_params = CertificateParams::new(vec!["quic-waypipe-client".to_string()])
        .context("failed to build client cert params")?;
    let mut client_dn = DistinguishedName::new();
    client_dn.push(DnType::CommonName, "quic-waypipe-client");
    client_params.distinguished_name = client_dn;
    client_params.is_ca = IsCa::NoCa;
    client_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    client_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let client_cert = client_params
        .self_signed(&client_key_pair)
        .context("failed to self-sign client certificate")?;

    let server_cert_path = out_dir.join(SERVER_CERT_FILENAME);
    let server_key_path = out_dir.join(SERVER_KEY_FILENAME);
    let client_cert_path = out_dir.join(CLIENT_CERT_FILENAME);
    let client_key_path = out_dir.join(CLIENT_KEY_FILENAME);

    fs::write(&server_cert_path, server_cert.pem())
        .with_context(|| format!("failed to write {}", server_cert_path.display()))?;
    write_private_pem(&server_key_path, &server_key_pair.serialize_pem())?;
    fs::write(&client_cert_path, client_cert.pem())
        .with_context(|| format!("failed to write {}", client_cert_path.display()))?;
    write_private_pem(&client_key_path, &client_key_pair.serialize_pem())?;

    Ok(GeneratedCerts {
        server_cert: server_cert_path,
        server_key: server_key_path,
        client_cert: client_cert_path,
        client_key: client_key_path,
    })
}

fn write_private_pem(path: &Path, pem: &str) -> Result<()> {
    fs::write(path, pem).with_context(|| format!("failed to write {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set 0600 permissions on {}", path.display()))?;
    }
    Ok(())
}
