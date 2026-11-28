//! Server configuration shared by the binary and the MQTT bridge.

use std::path::PathBuf;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MQTT_HOST: &str = "127.0.0.1";
pub const DEFAULT_MQTT_PORT: u16 = 1883;
pub const DEFAULT_MQTT_CLIENT_ID: &str = "screen-spy-server";
pub const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";
pub const DEFAULT_BASE_TOPIC: &str = "screen-spy";
pub const DEFAULT_ONVIF_BIND: &str = "0.0.0.0:8080";

/// Home Assistant MQTT bridge settings. Disabled by default; the server runs
/// normally when the broker is unreachable. `tls = false` (the default) keeps
/// the existing plaintext path; see [`MqttConfig::validate`] for the rules
/// around the optional TLS keys.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct MqttConfig {
    pub enabled: bool,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub client_id: String,
    pub discovery_prefix: String,
    pub base_topic: String,
    /// Interval between automatic stills published to the camera entity.
    /// `0` disables periodic stills.
    pub snapshot_interval_secs: u64,
    /// Connect over MQTT TLS (`mqtts`). `false` keeps plaintext MQTT.
    pub tls: bool,
    /// Optional private CA (PEM) used to verify the broker. When set it
    /// *replaces* the system trust store; when unset the system trust store is
    /// used.
    pub ca_file: Option<PathBuf>,
    /// Optional client certificate for brokers that require mTLS. Requires
    /// `client_key`.
    pub client_cert: Option<PathBuf>,
    /// Optional client private key for `client_cert`.
    pub client_key: Option<PathBuf>,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            host: DEFAULT_MQTT_HOST.to_string(),
            port: DEFAULT_MQTT_PORT,
            username: String::new(),
            password: String::new(),
            client_id: DEFAULT_MQTT_CLIENT_ID.to_string(),
            discovery_prefix: DEFAULT_DISCOVERY_PREFIX.to_string(),
            base_topic: DEFAULT_BASE_TOPIC.to_string(),
            snapshot_interval_secs: 0,
            tls: false,
            ca_file: None,
            client_cert: None,
            client_key: None,
        }
    }
}

impl MqttConfig {
    pub fn broker_address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    /// Structural validation. File contents are checked when the client TLS
    /// configuration is built ([`crate::tls::build_mqtt_client_config`]), so a
    /// missing `ca_file`/`client_cert`/`client_key` fails at startup with the
    /// key named rather than being deferred to the reconnect loop.
    pub fn validate(&self) -> Result<()> {
        if !self.tls {
            if self.ca_file.is_some() {
                bail!("mqtt.ca_file is set but mqtt.tls = false");
            }
            if self.client_cert.is_some() {
                bail!("mqtt.client_cert is set but mqtt.tls = false");
            }
            if self.client_key.is_some() {
                bail!("mqtt.client_key is set but mqtt.tls = false");
            }
        }
        match (&self.client_cert, &self.client_key) {
            (Some(_), None) => bail!("mqtt.client_cert is set but mqtt.client_key is missing"),
            (None, Some(_)) => bail!("mqtt.client_key is set but mqtt.client_cert is missing"),
            _ => {}
        }
        Ok(())
    }

    /// Full `[mqtt]` table for `server.toml`. Credentials are intentionally
    /// left blank in the generated example.
    pub fn example_toml() -> &'static str {
        r#"
[mqtt]
enabled = false
host = "127.0.0.1"
port = 1883
username = ""
password = ""
client_id = "screen-spy-server"
discovery_prefix = "homeassistant"
base_topic = "screen-spy"
snapshot_interval_secs = 0
tls = false
# ca_file = "/etc/screen-spy/mqtt-ca.crt"          # verify the broker; replaces system roots
# client_cert = "/etc/screen-spy/mqtt-client.crt"  # optional mTLS
# client_key = "/etc/screen-spy/mqtt-client.key"
"#
    }
}

/// How the server treats client certificates. `Required` is implied when a
/// `client_ca` is configured unless this is set explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClientAuth {
    None,
    Optional,
    Required,
}

/// `[onvif]`: a discoverable ONVIF Profile S device. Disabled by default. When
/// enabled the server answers WS-Discovery probes on UDP 3702 and serves the
/// Device + Media SOAP services on `bind`. One ONVIF device maps to the whole
/// server; each connected agent is one profile.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct OnvifConfig {
    pub enabled: bool,
    pub bind: String,
    /// Public origin advertised as the ONVIF XAddr via WS-Discovery, e.g.
    /// `http://screen-spy.lan:8080`. When absent the bind address is used;
    /// required when `bind` is a wildcard (see [`OnvifConfig::validate`]).
    pub public_base_url: Option<String>,
}

impl Default for OnvifConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: DEFAULT_ONVIF_BIND.to_string(),
            public_base_url: None,
        }
    }
}

impl OnvifConfig {
    /// Structural validation. A wildcard bind with no `public_base_url` would
    /// advertise an unreachable 127.0.0.1 XAddr, so it is rejected here.
    pub fn validate(&self) -> Result<()> {
        if !self.enabled || self.public_base_url.is_some() {
            return Ok(());
        }
        if let Ok(addr) = self.bind.parse::<std::net::SocketAddr>() {
            if addr.ip().is_unspecified() {
                bail!(
                    "onvif.enabled = true with a wildcard bind ({}) requires \
                     onvif.public_base_url so probe replies advertise a reachable address",
                    self.bind
                );
            }
        }
        Ok(())
    }

    /// Commented `[onvif]` example for `server.toml`. Disabled by default.
    pub fn example_toml() -> &'static str {
        r#"
# [onvif]                   # discoverable ONVIF Profile S device; off by default
# enabled = false
# bind = "0.0.0.0:8080"
# public_base_url = "http://screen-spy.example.lan:8080"
"#
    }
}

/// Minimum negotiated TLS version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TlsVersion {
    #[serde(rename = "1.2")]
    Tls12,
    #[serde(rename = "1.3")]
    Tls13,
}

/// `[tls]`: HTTPS for the control plane and `wss://` for agents. Disabled by
/// default so plain HTTP/WS remains the zero-config path.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct TlsConfig {
    pub enabled: bool,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
    /// CA bundle used to verify agent/client certificates.
    pub client_ca: Option<PathBuf>,
    /// `none`, `optional`, or `required`. Unset means `required` when
    /// `client_ca` is present, otherwise `none`.
    pub client_auth: Option<ClientAuth>,
    /// `1.2` (default) or `1.3`.
    pub min_version: Option<TlsVersion>,
}

impl TlsConfig {
    pub fn effective_client_auth(&self) -> ClientAuth {
        self.client_auth.unwrap_or(if self.client_ca.is_some() {
            ClientAuth::Required
        } else {
            ClientAuth::None
        })
    }

    /// Structural validation. Certificate contents are checked when the TLS
    /// configuration is built.
    pub fn validate(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if self.cert.is_none() || self.key.is_none() {
            bail!("tls.enabled = true requires both tls.cert and tls.key");
        }
        if self.effective_client_auth() != ClientAuth::None && self.client_ca.is_none() {
            bail!("tls.client_auth = \"optional\"/\"required\" requires tls.client_ca");
        }
        Ok(())
    }

    /// Full `[tls]` table for `server.toml`.
    pub fn example_toml() -> &'static str {
        r#"
[tls]
enabled = false
# cert = "/etc/screen-spy/server.crt"
# key = "/etc/screen-spy/server.key"
# client_ca = "/etc/screen-spy/ca.crt"
# client_auth = "required"   # none | optional | required
# min_version = "1.2"        # 1.2 | 1.3
"#
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn mqtt_defaults_are_disabled_and_local() {
        let cfg = MqttConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 1883);
        assert_eq!(cfg.discovery_prefix, "homeassistant");
        assert_eq!(cfg.base_topic, "screen-spy");
        assert_eq!(cfg.snapshot_interval_secs, 0);
    }

    #[cfg_attr(test, test)]
    fn mqtt_config_parses_partial_table() {
        let cfg: MqttConfig = toml::from_str(
            r#"
enabled = true
host = "broker.lan"
snapshot_interval_secs = 30
"#,
        )
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.host, "broker.lan");
        assert_eq!(cfg.port, 1883);
        assert_eq!(cfg.client_id, DEFAULT_MQTT_CLIENT_ID);
        assert_eq!(cfg.snapshot_interval_secs, 30);
        assert!(!cfg.tls);
        assert!(cfg.ca_file.is_none());
        assert!(cfg.client_cert.is_none());
        assert!(cfg.client_key.is_none());
    }

    #[cfg_attr(test, test)]
    fn mqtt_tls_config_parses_and_roundtrips() {
        let cfg: MqttConfig = toml::from_str(
            r#"
enabled = true
tls = true
ca_file = "/srv/tls/mqtt-ca.crt"
client_cert = "/srv/tls/mqtt-client.crt"
client_key = "/srv/tls/mqtt-client.key"
"#,
        )
        .unwrap();
        assert!(cfg.tls);
        assert_eq!(
            cfg.ca_file.as_deref(),
            Some(std::path::Path::new("/srv/tls/mqtt-ca.crt"))
        );
        assert!(cfg.validate().is_ok());

        let text = toml::to_string(&cfg).unwrap();
        let back: MqttConfig = toml::from_str(&text).unwrap();
        assert_eq!(cfg, back);
        assert!(MqttConfig::example_toml().contains("tls = false"));
    }

    #[cfg_attr(test, test)]
    fn mqtt_tls_validation_names_the_right_key() {
        // tls = false with any TLS path set is a config error.
        let cases = [
            (
                "ca_file",
                MqttConfig {
                    ca_file: Some(PathBuf::from("ca.crt")),
                    ..MqttConfig::default()
                },
            ),
            (
                "client_cert",
                MqttConfig {
                    client_cert: Some(PathBuf::from("client.crt")),
                    ..MqttConfig::default()
                },
            ),
            (
                "client_key",
                MqttConfig {
                    client_key: Some(PathBuf::from("client.key")),
                    ..MqttConfig::default()
                },
            ),
        ];
        for (key, cfg) in cases {
            let err = cfg.validate().unwrap_err();
            assert!(
                format!("{err:#}").contains(&format!("mqtt.{key}")),
                "error for {key} should name mqtt.{key}: {err:#}"
            );
        }

        // client_cert xor client_key.
        let cert_only = MqttConfig {
            tls: true,
            client_cert: Some(PathBuf::from("client.crt")),
            ..MqttConfig::default()
        };
        let err = cert_only.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("mqtt.client_key"),
            "cert-only error should name the missing mqtt.client_key: {err:#}"
        );

        let key_only = MqttConfig {
            tls: true,
            client_key: Some(PathBuf::from("client.key")),
            ..MqttConfig::default()
        };
        let err = key_only.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("mqtt.client_cert"),
            "key-only error should name the missing mqtt.client_cert: {err:#}"
        );

        // Valid combinations.
        assert!(MqttConfig {
            tls: true,
            ..MqttConfig::default()
        }
        .validate()
        .is_ok());
        assert!(MqttConfig {
            tls: true,
            ca_file: Some(PathBuf::from("ca.crt")),
            client_cert: Some(PathBuf::from("client.crt")),
            client_key: Some(PathBuf::from("client.key")),
            ..MqttConfig::default()
        }
        .validate()
        .is_ok());
    }

    #[cfg_attr(test, test)]
    fn tls_defaults_are_disabled_and_client_auth_is_implied() {
        let cfg = TlsConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.effective_client_auth(), ClientAuth::None);
        assert!(cfg.validate().is_ok());

        let implied = TlsConfig {
            client_ca: Some(PathBuf::from("ca.crt")),
            ..Default::default()
        };
        assert_eq!(implied.effective_client_auth(), ClientAuth::Required);

        let explicit_none = TlsConfig {
            client_ca: Some(PathBuf::from("ca.crt")),
            client_auth: Some(ClientAuth::None),
            ..Default::default()
        };
        assert_eq!(explicit_none.effective_client_auth(), ClientAuth::None);

        let enabled_without_files = TlsConfig {
            enabled: true,
            ..Default::default()
        };
        assert!(enabled_without_files.validate().is_err());

        let client_auth_without_ca = TlsConfig {
            enabled: true,
            cert: Some(PathBuf::from("s.crt")),
            key: Some(PathBuf::from("s.key")),
            client_auth: Some(ClientAuth::Optional),
            ..Default::default()
        };
        assert!(client_auth_without_ca.validate().is_err());
    }

    #[cfg_attr(test, test)]
    fn onvif_defaults_are_disabled_and_local() {
        let cfg = OnvifConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.bind, DEFAULT_ONVIF_BIND);
        assert!(cfg.public_base_url.is_none());
        assert!(OnvifConfig::example_toml().contains("# [onvif]"));
    }

    #[cfg_attr(test, test)]
    fn onvif_config_parses_partial_table() {
        let cfg: OnvifConfig = toml::from_str(
            r#"
enabled = true
bind = "127.0.0.1:18080"
public_base_url = "http://spy.lan:8080"
"#,
        )
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.bind, "127.0.0.1:18080");
        assert_eq!(cfg.public_base_url.as_deref(), Some("http://spy.lan:8080"));
    }

    #[cfg_attr(test, test)]
    fn onvif_wildcard_bind_requires_public_base_url() {
        let wildcard = OnvifConfig {
            enabled: true,
            bind: "0.0.0.0:8080".to_string(),
            public_base_url: None,
        };
        let err = wildcard.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("onvif.public_base_url"),
            "error should name the missing key: {err:#}"
        );

        // A wildcard bind with a public origin, and an explicit bind without
        // one, are both fine.
        assert!(OnvifConfig {
            enabled: true,
            bind: "0.0.0.0:8080".to_string(),
            public_base_url: Some("http://spy.lan:8080".to_string()),
        }
        .validate()
        .is_ok());
        assert!(OnvifConfig {
            enabled: true,
            bind: "127.0.0.1:8080".to_string(),
            public_base_url: None,
        }
        .validate()
        .is_ok());
        // Disabled devices are not validated.
        assert!(OnvifConfig {
            enabled: false,
            bind: "0.0.0.0:8080".to_string(),
            public_base_url: None,
        }
        .validate()
        .is_ok());
    }

    #[cfg_attr(test, test)]
    fn tls_config_parses_and_versions_roundtrip() {
        let cfg: TlsConfig = toml::from_str(
            r#"
enabled = true
cert = "/srv/tls/server.crt"
key = "/srv/tls/server.key"
client_ca = "/srv/tls/ca.crt"
client_auth = "optional"
min_version = "1.3"
"#,
        )
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.client_auth, Some(ClientAuth::Optional));
        assert_eq!(cfg.min_version, Some(TlsVersion::Tls13));
        assert_eq!(cfg.effective_client_auth(), ClientAuth::Optional);
        assert!(cfg.validate().is_ok());

        let text = toml::to_string(&cfg).unwrap();
        let back: TlsConfig = toml::from_str(&text).unwrap();
        assert_eq!(cfg, back);
        assert!(TlsConfig::example_toml().contains("[tls]"));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "mqtt_defaults_are_disabled_and_local",
                mqtt_defaults_are_disabled_and_local,
            ),
            (
                "mqtt_config_parses_partial_table",
                mqtt_config_parses_partial_table,
            ),
            (
                "mqtt_tls_config_parses_and_roundtrips",
                mqtt_tls_config_parses_and_roundtrips,
            ),
            (
                "mqtt_tls_validation_names_the_right_key",
                mqtt_tls_validation_names_the_right_key,
            ),
            (
                "tls_defaults_are_disabled_and_client_auth_is_implied",
                tls_defaults_are_disabled_and_client_auth_is_implied,
            ),
            (
                "tls_config_parses_and_versions_roundtrip",
                tls_config_parses_and_versions_roundtrip,
            ),
            (
                "onvif_defaults_are_disabled_and_local",
                onvif_defaults_are_disabled_and_local,
            ),
            (
                "onvif_config_parses_partial_table",
                onvif_config_parses_partial_table,
            ),
            (
                "onvif_wildcard_bind_requires_public_base_url",
                onvif_wildcard_bind_requires_public_base_url,
            ),
        ]
    }
}
