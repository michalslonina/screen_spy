//! `pki`: a small private certificate authority for the control plane.
//!
//! `init-ca` creates a self-signed Ed25519 CA. `issue` signs a server or
//! client leaf with the requested SANs and extended key usage. `show` prints
//! the public properties of a certificate. Private keys are written 0600 and
//! are never printed.

use std::net::IpAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use rcgen::{
    BasicConstraints, CertificateParams, DnType, DnValue, ExtendedKeyUsagePurpose, IsCa, KeyPair,
    KeyUsagePurpose, SanType, PKCS_ED25519,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};

/// How long a CA and a leaf remain valid.
const CA_DAYS: i64 = 3650;
const LEAF_DAYS: i64 = 825;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertKind {
    Server,
    Client,
}

pub struct Output {
    pub key_path: PathBuf,
    pub cert_path: PathBuf,
    /// Colon-separated uppercase SHA-256 of the certificate DER.
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CertInfo {
    pub subject: String,
    pub sans: Vec<String>,
    pub not_before: String,
    pub not_after: String,
    pub fingerprint: String,
}

fn fingerprint(der: &[u8]) -> String {
    let digest = Sha256::digest(der);
    digest
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn write_cert(path: &Path, pem: &str) -> Result<()> {
    std::fs::write(path, pem.as_bytes()).with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
            .with_context(|| format!("setting permissions on {}", path.display()))?;
    }
    Ok(())
}

fn ensure_absent(path: &Path) -> Result<()> {
    if path.exists() {
        bail!("refusing to overwrite existing {}", path.display());
    }
    Ok(())
}

fn validity(days: i64) -> (OffsetDateTime, OffsetDateTime) {
    let now = OffsetDateTime::now_utc();
    (now - Duration::days(1), now + Duration::days(days))
}

/// Create `<name>.key` (0600) and `<name>.crt` (0644) for a self-signed CA.
pub fn init_ca(name: &str, dir: &Path) -> Result<Output> {
    if !crate::keygen::valid_key_name(name) {
        bail!(
            "invalid CA name {name:?}: use 1-64 characters from [A-Za-z0-9._-], \
             not starting with a dot"
        );
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating config directory {}", dir.display()))?;
    screen_spy_common::set_private_dir(dir)?;

    let key_path = dir.join(format!("{name}.key"));
    let cert_path = dir.join(format!("{name}.crt"));
    ensure_absent(&key_path)?;
    ensure_absent(&cert_path)?;

    let key = KeyPair::generate_for(&PKCS_ED25519).context("generating a CA keypair")?;
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let (not_before, not_after) = validity(CA_DAYS);
    params.not_before = not_before;
    params.not_after = not_after;
    let cert = params
        .self_signed(&key)
        .context("signing the CA certificate")?;

    screen_spy_common::write_private_file(&key_path, key.serialize_pem().as_bytes())?;
    write_cert(&cert_path, &cert.pem())?;

    Ok(Output {
        key_path,
        cert_path,
        fingerprint: fingerprint(cert.der().as_ref()),
    })
}

struct CaFiles {
    cert: PathBuf,
    key: PathBuf,
}

/// Resolve `--ca`: an existing certificate path (its sibling `.key` is used) or
/// a CA name under `dir` (`<name>.crt` / `<name>.key`).
fn resolve_ca(ca: &str, dir: &Path) -> Result<CaFiles> {
    let given = PathBuf::from(ca);
    if given.is_file() {
        let key = match given.extension().and_then(|ext| ext.to_str()) {
            Some("crt") | Some("pem") => given.with_extension("key"),
            Some("key") => given.with_extension("crt"),
            _ => bail!(
                "cannot infer the CA key for {}; point --ca at <name>.crt",
                given.display()
            ),
        };
        if !key.is_file() {
            bail!(
                "CA key not found next to {}: {}",
                given.display(),
                key.display()
            );
        }
        return Ok(CaFiles { cert: given, key });
    }

    if !crate::keygen::valid_key_name(ca) {
        bail!("CA {ca:?} is neither an existing certificate file nor a valid CA name");
    }
    let cert = dir.join(format!("{ca}.crt"));
    let key = dir.join(format!("{ca}.key"));
    if !cert.is_file() || !key.is_file() {
        bail!(
            "CA {ca:?} not found under {} (expected {}.crt and {}.key)",
            dir.display(),
            ca,
            ca
        );
    }
    Ok(CaFiles { cert, key })
}

fn san_from_dns(name: &str) -> Result<SanType> {
    let ia5 = name
        .try_into()
        .with_context(|| format!("{name:?} is not a valid DNS subject alternative name"))?;
    Ok(SanType::DnsName(ia5))
}

/// Issue `<name>.key`/`<name>.crt` signed by `ca`.
pub fn issue(
    name: &str,
    ca: &str,
    kind: CertKind,
    san_dns: &[String],
    san_ip: &[IpAddr],
    dir: &Path,
) -> Result<Output> {
    if !crate::keygen::valid_key_name(name) {
        bail!(
            "invalid certificate name {name:?}: use 1-64 characters from [A-Za-z0-9._-], \
             not starting with a dot"
        );
    }
    std::fs::create_dir_all(dir)
        .with_context(|| format!("creating config directory {}", dir.display()))?;
    screen_spy_common::set_private_dir(dir)?;

    let key_path = dir.join(format!("{name}.key"));
    let cert_path = dir.join(format!("{name}.crt"));
    ensure_absent(&key_path)?;
    ensure_absent(&cert_path)?;

    let ca_files = resolve_ca(ca, dir)?;
    let ca_cert_pem = std::fs::read_to_string(&ca_files.cert)
        .with_context(|| format!("reading CA certificate {}", ca_files.cert.display()))?;
    let ca_key_pem = std::fs::read_to_string(&ca_files.key)
        .with_context(|| format!("reading CA key {}", ca_files.key.display()))?;
    let ca_params = CertificateParams::from_ca_cert_pem(&ca_cert_pem)
        .with_context(|| format!("parsing CA certificate {}", ca_files.cert.display()))?;
    let ca_key = KeyPair::from_pem(&ca_key_pem)
        .with_context(|| format!("parsing CA key {}", ca_files.key.display()))?;
    // Re-sign the parsed CA parameters to obtain the issuer object `signed_by`
    // needs. Ed25519 is deterministic, so this reproduces the stored CA.
    let ca_cert = ca_params
        .self_signed(&ca_key)
        .context("reconstructing the CA certificate")?;

    let key = KeyPair::generate_for(&PKCS_ED25519).context("generating a leaf keypair")?;
    let mut params = CertificateParams::default();
    params
        .distinguished_name
        .push(DnType::CommonName, name.to_string());
    let (not_before, not_after) = validity(LEAF_DAYS);
    params.not_before = not_before;
    params.not_after = not_after;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];

    if kind == CertKind::Server && san_dns.is_empty() && san_ip.is_empty() {
        params.subject_alt_names.push(san_from_dns("localhost")?);
        params
            .subject_alt_names
            .push(SanType::IpAddress("127.0.0.1".parse()?));
        params
            .subject_alt_names
            .push(SanType::IpAddress("::1".parse()?));
    } else {
        for name in san_dns {
            params.subject_alt_names.push(san_from_dns(name)?);
        }
    }
    for ip in san_ip {
        params.subject_alt_names.push(SanType::IpAddress(*ip));
    }

    params.extended_key_usages.push(match kind {
        CertKind::Server => ExtendedKeyUsagePurpose::ServerAuth,
        CertKind::Client => ExtendedKeyUsagePurpose::ClientAuth,
    });

    let cert = params
        .signed_by(&key, &ca_cert, &ca_key)
        .context("signing the certificate")?;

    screen_spy_common::write_private_file(&key_path, key.serialize_pem().as_bytes())?;
    write_cert(&cert_path, &cert.pem())?;

    Ok(Output {
        key_path,
        cert_path,
        fingerprint: fingerprint(cert.der().as_ref()),
    })
}

fn dn_value_text(value: &DnValue) -> String {
    match value {
        DnValue::Utf8String(text) => text.clone(),
        DnValue::PrintableString(text) => text.to_string(),
        DnValue::Ia5String(text) => text.to_string(),
        DnValue::TeletexString(text) => text.to_string(),
        other => format!("{other:?}"),
    }
}

fn san_text(san: &SanType) -> String {
    match san {
        SanType::DnsName(name) => format!("DNS:{}", name.as_str()),
        SanType::IpAddress(ip) => format!("IP:{ip}"),
        SanType::Rfc822Name(name) => format!("email:{}", name.as_str()),
        SanType::URI(uri) => format!("URI:{}", uri.as_str()),
        other => format!("{other:?}"),
    }
}

/// Read a certificate and describe its public properties.
pub fn show(cert_path: &Path) -> Result<CertInfo> {
    let pem = std::fs::read(cert_path)
        .with_context(|| format!("reading certificate {}", cert_path.display()))?;
    let mut reader = &pem[..];
    let der = rustls_pemfile::certs(&mut reader)
        .next()
        .transpose()
        .with_context(|| format!("parsing certificate {}", cert_path.display()))?
        .with_context(|| format!("no certificate found in {}", cert_path.display()))?;
    let params = CertificateParams::from_ca_cert_der(&der)
        .with_context(|| format!("parsing certificate {}", cert_path.display()))?;

    let subject = match params.distinguished_name.get(&DnType::CommonName) {
        Some(value) => format!("CN={}", dn_value_text(value)),
        None => "(no common name)".to_string(),
    };
    let format_time = |value: OffsetDateTime| {
        value
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_else(|_| value.unix_timestamp().to_string())
    };
    Ok(CertInfo {
        subject,
        sans: params
            .subject_alt_names
            .iter()
            .map(san_text)
            .collect::<Vec<_>>(),
        not_before: format_time(params.not_before),
        not_after: format_time(params.not_after),
        fingerprint: fingerprint(der.as_ref()),
    })
}
