//! rustls server configuration for HTTPS and `wss://`.
//!
//! The workspace enables more than one rustls crypto provider (ring for
//! reqwest, aws-lc-rs for rumqttc), so every builder here names the ring
//! provider explicitly rather than relying on the process-wide default.

use std::path::Path;
use std::sync::Arc;

use anyhow::{bail, Context, Result};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::WebPkiClientVerifier;
use rustls::{ClientConfig, RootCertStore, ServerConfig, SupportedProtocolVersion};

use crate::config::{ClientAuth, MqttConfig, TlsConfig, TlsVersion};

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn load_certificates(path: &Path) -> Result<Vec<CertificateDer<'static>>> {
    let data = std::fs::read(path)
        .with_context(|| format!("reading TLS certificate {}", path.display()))?;
    let mut reader = &data[..];
    let certs = rustls_pemfile::certs(&mut reader)
        .collect::<std::result::Result<Vec<_>, _>>()
        .with_context(|| format!("parsing TLS certificate {}", path.display()))?;
    if certs.is_empty() {
        bail!("no certificates found in {}", path.display());
    }
    Ok(certs)
}

fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>> {
    let data = std::fs::read(path)
        .with_context(|| format!("reading TLS private key {}", path.display()))?;
    let mut reader = &data[..];
    rustls_pemfile::private_key(&mut reader)
        .with_context(|| format!("parsing TLS private key {}", path.display()))?
        .with_context(|| format!("no private key found in {}", path.display()))
}

/// Build a rustls server configuration from `[tls]`. Fatal on missing or
/// invalid files, so a misconfigured HTTPS server never silently serves
/// plaintext.
pub fn build_server_config(cfg: &TlsConfig) -> Result<Arc<ServerConfig>> {
    cfg.validate()?;
    if !cfg.enabled {
        bail!("TLS is not enabled in [tls]");
    }
    let cert_path = cfg
        .cert
        .as_deref()
        .context("tls.cert is required when tls.enabled = true")?;
    let key_path = cfg
        .key
        .as_deref()
        .context("tls.key is required when tls.enabled = true")?;

    let provider = provider();
    let versions: &[&'static SupportedProtocolVersion] =
        match cfg.min_version.unwrap_or(TlsVersion::Tls12) {
            TlsVersion::Tls12 => &[&rustls::version::TLS12, &rustls::version::TLS13],
            TlsVersion::Tls13 => &[&rustls::version::TLS13],
        };
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .context("selecting the configured TLS protocol versions")?;

    let auth = cfg.effective_client_auth();
    let builder = match auth {
        ClientAuth::None => builder.with_no_client_auth(),
        ClientAuth::Optional | ClientAuth::Required => {
            let ca_path = cfg
                .client_ca
                .as_deref()
                .context("tls.client_ca is required for client certificate authentication")?;
            let mut roots = RootCertStore::empty();
            let (added, ignored) = roots.add_parsable_certificates(load_certificates(ca_path)?);
            if added == 0 {
                bail!(
                    "no usable CA certificates in {} ({ignored} ignored)",
                    ca_path.display()
                );
            }
            let verifier_builder =
                WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider);
            let verifier = if auth == ClientAuth::Optional {
                verifier_builder.allow_unauthenticated()
            } else {
                verifier_builder
            }
            .build()
            .context("building the client certificate verifier")?;
            builder.with_client_cert_verifier(verifier)
        }
    };

    let certs = load_certificates(cert_path)?;
    let key = load_private_key(key_path)?;
    let config = builder
        .with_single_cert(certs, key)
        .context("installing the TLS certificate and key")?;
    Ok(Arc::new(config))
}

/// Build a **server-auth-only** rustls configuration for the media plane,
/// reusing `[tls].cert`/`[tls].key`. Media TLS never requires a client
/// certificate (ffmpeg publishers and RTSP players do not present one), so this
/// always calls `with_no_client_auth()`. `[tls].enabled` is not consulted here:
/// the control plane may stay plain HTTP while the media plane runs RTMPS/RTSPS.
pub fn build_media_server_config(cfg: &TlsConfig) -> Result<Arc<ServerConfig>> {
    let cert_path = cfg
        .cert
        .as_deref()
        .context("[media] rtmps_bind/rtsps_bind requires tls.cert")?;
    let key_path = cfg
        .key
        .as_deref()
        .context("[media] rtmps_bind/rtsps_bind requires tls.key")?;

    let provider = provider();
    let versions: &[&'static SupportedProtocolVersion] =
        match cfg.min_version.unwrap_or(TlsVersion::Tls12) {
            TlsVersion::Tls12 => &[&rustls::version::TLS12, &rustls::version::TLS13],
            TlsVersion::Tls13 => &[&rustls::version::TLS13],
        };
    let builder = ServerConfig::builder_with_provider(provider.clone())
        .with_protocol_versions(versions)
        .context("selecting the configured TLS protocol versions")?;
    let certs = load_certificates(cert_path)?;
    let key = load_private_key(key_path)?;
    let config = builder
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .context("installing the media TLS certificate and key")?;
    Ok(Arc::new(config))
}

/// Build a rustls **client** configuration for the MQTT bridge from `[mqtt]`.
///
/// `mqtt.ca_file`, when set, *replaces* the system trust store; otherwise the
/// platform trust store is loaded via `rustls-native-certs`. `client_cert` +
/// `client_key` enable mTLS. Fatal on a missing or invalid file, so a
/// misconfigured bridge never silently falls back to plaintext. The caller is
/// responsible for having run [`MqttConfig::validate`] first.
pub fn build_mqtt_client_config(cfg: &MqttConfig) -> Result<Arc<ClientConfig>> {
    let provider = provider();
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .context("selecting the MQTT TLS protocol versions")?;

    let roots = match cfg.ca_file.as_deref() {
        Some(ca_file) => {
            let mut roots = RootCertStore::empty();
            let (added, ignored) = roots.add_parsable_certificates(
                load_certificates(ca_file)
                    .with_context(|| format!("reading mqtt.ca_file {}", ca_file.display()))?,
            );
            if added == 0 {
                bail!(
                    "no usable CA certificates in mqtt.ca_file {} ({ignored} ignored)",
                    ca_file.display()
                );
            }
            roots
        }
        None => {
            let loaded = rustls_native_certs::load_native_certs();
            if loaded.certs.is_empty() {
                bail!(
                    "mqtt.tls = true but no system CA certificates were found \
                     (set mqtt.ca_file or install system roots)"
                );
            }
            let mut roots = RootCertStore::empty();
            let (added, _ignored) = roots.add_parsable_certificates(loaded.certs);
            if added == 0 {
                bail!("no usable system CA certificates; set mqtt.ca_file");
            }
            roots
        }
    };
    let builder = builder.with_root_certificates(roots);

    let config = match (cfg.client_cert.as_deref(), cfg.client_key.as_deref()) {
        (Some(cert_file), Some(key_file)) => {
            let certs = load_certificates(cert_file)
                .with_context(|| format!("reading mqtt.client_cert {}", cert_file.display()))?;
            let key = load_private_key(key_file)
                .with_context(|| format!("reading mqtt.client_key {}", key_file.display()))?;
            builder
                .with_client_auth_cert(certs, key)
                .context("installing the MQTT client certificate and key")?
        }
        _ => builder.with_no_client_auth(),
    };
    Ok(Arc::new(config))
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-tls-test-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[cfg_attr(test, test)]
    fn tls_build_fails_on_missing_files() {
        let dir = temp_dir("missing");
        let cfg = TlsConfig {
            enabled: true,
            cert: Some(dir.join("nope.crt")),
            key: Some(dir.join("nope.key")),
            ..Default::default()
        };
        let error = build_server_config(&cfg).unwrap_err().to_string();
        assert!(error.contains("nope.crt"), "unexpected error: {error}");

        let disabled = TlsConfig::default();
        assert!(build_server_config(&disabled).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "test-support")]
    #[cfg_attr(test, test)]
    fn media_tls_config_builds_from_tls_cert_and_key() {
        let dir = temp_dir("media-tls");
        let pki = super::test_support::generate(&dir, &["localhost"]).unwrap();
        // `client_auth = required` is irrelevant to the media plane: it always
        // builds server-auth-only, so the config must succeed anyway.
        let config = build_media_server_config(&pki.tls_config(crate::ClientAuth::Required))
            .expect("media TLS config");
        drop(config);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "tls_build_fails_on_missing_files",
                tls_build_fails_on_missing_files,
            ),
            (
                "media_tls_config_builds_from_tls_cert_and_key",
                media_tls_config_builds_from_tls_cert_and_key,
            ),
        ]
    }
}

/// Test-only PKI and HTTPS server helpers, shared by the CLI and agent tests.
#[cfg(feature = "test-support")]
pub mod test_support {
    use std::net::SocketAddr;
    use std::path::{Path, PathBuf};

    use anyhow::{Context, Result};
    use rcgen::{
        BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair,
        KeyUsagePurpose, SanType, PKCS_ED25519,
    };

    use super::build_server_config;
    use crate::config::{ClientAuth, TlsConfig};

    pub struct TestPki {
        pub dir: PathBuf,
        pub ca_cert: PathBuf,
        pub server_cert: PathBuf,
        pub server_key: PathBuf,
        pub client_cert: PathBuf,
        pub client_key: PathBuf,
    }

    fn write_leaf(
        dir: &Path,
        name: &str,
        ca_cert: &rcgen::Certificate,
        ca_key: &KeyPair,
        server: bool,
        sans: Vec<SanType>,
    ) -> Result<(PathBuf, PathBuf)> {
        let key = KeyPair::generate_for(&PKCS_ED25519).context("generating a test key")?;
        let mut params = CertificateParams::default();
        params.distinguished_name.push(DnType::CommonName, name);
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.subject_alt_names = sans;
        params.extended_key_usages.push(if server {
            ExtendedKeyUsagePurpose::ServerAuth
        } else {
            ExtendedKeyUsagePurpose::ClientAuth
        });
        let cert = params
            .signed_by(&key, ca_cert, ca_key)
            .context("signing a test certificate")?;
        let cert_path = dir.join(format!("{name}.crt"));
        let key_path = dir.join(format!("{name}.key"));
        std::fs::write(&cert_path, cert.pem())?;
        std::fs::write(&key_path, key.serialize_pem())?;
        Ok((cert_path, key_path))
    }

    /// Generate a CA plus a server certificate for `server_names` and one
    /// client certificate under `dir`.
    pub fn generate(dir: &Path, server_names: &[&str]) -> Result<TestPki> {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating test PKI directory {}", dir.display()))?;

        let ca_key = KeyPair::generate_for(&PKCS_ED25519).context("generating a test CA key")?;
        let mut ca_params = CertificateParams::default();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "screen-spy-test-ca");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![
            KeyUsagePurpose::KeyCertSign,
            KeyUsagePurpose::CrlSign,
            KeyUsagePurpose::DigitalSignature,
        ];
        let ca_cert = ca_params
            .self_signed(&ca_key)
            .context("signing the test CA")?;
        let ca_cert_path = dir.join("ca.crt");
        std::fs::write(&ca_cert_path, ca_cert.pem())?;

        let mut sans = vec![SanType::IpAddress("127.0.0.1".parse()?)];
        for name in server_names {
            sans.push(SanType::DnsName(
                (*name)
                    .try_into()
                    .with_context(|| format!("invalid test DNS name {name:?}"))?,
            ));
        }
        let (server_cert, server_key) = write_leaf(dir, "server", &ca_cert, &ca_key, true, sans)?;
        let (client_cert, client_key) =
            write_leaf(dir, "client", &ca_cert, &ca_key, false, Vec::new())?;

        Ok(TestPki {
            dir: dir.to_path_buf(),
            ca_cert: ca_cert_path,
            server_cert,
            server_key,
            client_cert,
            client_key,
        })
    }

    impl TestPki {
        pub fn tls_config(&self, client_auth: ClientAuth) -> TlsConfig {
            TlsConfig {
                enabled: true,
                cert: Some(self.server_cert.clone()),
                key: Some(self.server_key.clone()),
                client_ca: (client_auth != ClientAuth::None).then(|| self.ca_cert.clone()),
                client_auth: Some(client_auth),
                min_version: None,
            }
        }
    }

    /// Serve the real router over HTTPS on an ephemeral loopback port. The
    /// thread lives for the rest of the test process.
    pub fn spawn(hub: std::sync::Arc<crate::Hub>, config: TlsConfig) -> SocketAddr {
        let server_config = build_server_config(&config).expect("building test TLS config");
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("binding test TLS port");
        listener
            .set_nonblocking(true)
            .expect("making the test listener nonblocking");
        let addr = listener.local_addr().expect("reading the test TLS address");
        let app = crate::build_router(hub);
        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("building the test TLS runtime");
            runtime.block_on(async move {
                let server = axum_server::from_tcp_rustls(
                    listener,
                    axum_server::tls_rustls::RustlsConfig::from_config(server_config),
                )
                .expect("creating the test TLS server");
                let _ = server.serve(app.into_make_service()).await;
            });
        });
        addr
    }

    pub fn cases() -> Vec<(&'static str, fn())> {
        vec![("tls_test_pki_builds_all_client_auth_modes", || {
            let dir = std::env::temp_dir().join(format!(
                "screen-spy-tls-pki-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            let pki = generate(&dir, &["localhost"]).unwrap();
            assert!(pki.ca_cert.is_file());
            assert!(pki.server_cert.is_file());
            assert!(pki.client_cert.is_file());
            for auth in [ClientAuth::None, ClientAuth::Optional, ClientAuth::Required] {
                let cfg = pki.tls_config(auth);
                assert!(build_server_config(&cfg).is_ok(), "client_auth {auth:?}");
            }
            let _ = std::fs::remove_dir_all(&dir);
        })]
    }
}
