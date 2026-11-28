//! `keygen`: Ed25519 keypair plus a self-signed X.509 certificate.
//!
//! This is preparation for phase 11b mTLS. The private key is written 0600 and
//! is never printed or included in any status output.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair, SanType, PKCS_ED25519};
use sha2::{Digest, Sha256};

pub struct KeygenOutput {
    pub key_path: PathBuf,
    pub cert_path: PathBuf,
    /// Colon-separated uppercase SHA-256 of the certificate DER.
    pub fingerprint: String,
}

/// Reject names that could escape the config directory or are not DNS-safe.
pub fn valid_key_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.contains('/')
        && !name.contains('\\')
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn set_world_readable(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    }
    Ok(())
}

/// Generate `<name>.key` (0600) and `<name>.crt` (0644) under `dir`.
pub fn keygen(name: &str, dir: &Path) -> Result<KeygenOutput> {
    if !valid_key_name(name) {
        bail!(
            "invalid key name {name:?}: use 1-64 characters from [A-Za-z0-9._-], \
             not starting with a dot"
        );
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating config directory {}", dir.display()))?;
    screen_spy_common::set_private_dir(dir)?;

    let key_path = dir.join(format!("{name}.key"));
    let cert_path = dir.join(format!("{name}.crt"));
    if key_path.exists() {
        bail!("refusing to overwrite existing {}", key_path.display());
    }
    if cert_path.exists() {
        bail!("refusing to overwrite existing {}", cert_path.display());
    }

    let key_pair = KeyPair::generate_for(&PKCS_ED25519).context("generating an Ed25519 keypair")?;
    let mut params =
        CertificateParams::new(Vec::<String>::new()).context("building certificate parameters")?;
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    params
        .subject_alt_names
        .push(SanType::DnsName(name.try_into().with_context(|| {
            format!("{name:?} is not a valid certificate DNS name")
        })?));
    // A client identity that can also authenticate as a server on loopback.
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ClientAuth);
    params
        .extended_key_usages
        .push(ExtendedKeyUsagePurpose::ServerAuth);
    let cert = params
        .self_signed(&key_pair)
        .context("signing the self-signed certificate")?;

    let key_pem = key_pair.serialize_pem();
    let cert_pem = cert.pem();
    screen_spy_common::write_private_file(&key_path, key_pem.as_bytes())?;
    std::fs::write(&cert_path, cert_pem.as_bytes())
        .with_context(|| format!("writing {}", cert_path.display()))?;
    set_world_readable(&cert_path)?;

    let digest = Sha256::digest(cert.der().as_ref());
    let fingerprint = digest
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":");

    Ok(KeygenOutput {
        key_path,
        cert_path,
        fingerprint,
    })
}
