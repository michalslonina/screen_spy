//! Server configuration shared by the binary and the MQTT bridge.

use std::path::PathBuf;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_MQTT_HOST: &str = "127.0.0.1";
pub const DEFAULT_MQTT_PORT: u16 = 1883;
pub const DEFAULT_MQTT_CLIENT_ID: &str = "screen-spy-server";
pub const DEFAULT_DISCOVERY_PREFIX: &str = "homeassistant";
pub const DEFAULT_BASE_TOPIC: &str = "screen-spy";

/// Home Assistant MQTT bridge settings. Disabled by default; the server runs
/// normally when the broker is unreachable.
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
        }
    }
}

impl MqttConfig {
    pub fn broker_address(&self) -> String {
        format!("{}:{}", self.host, self.port)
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
                "tls_defaults_are_disabled_and_client_auth_is_implied",
                tls_defaults_are_disabled_and_client_auth_is_implied,
            ),
            (
                "tls_config_parses_and_versions_roundtrip",
                tls_config_parses_and_versions_roundtrip,
            ),
        ]
    }
}
