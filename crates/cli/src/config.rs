//! CLI configuration: `~/.config/screen-spy/cli.toml` plus flag/env precedence.

use std::path::{Path, PathBuf};

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

pub const DEFAULT_SERVER_URL: &str = "http://127.0.0.1:8787";
pub const DEFAULT_TIMEOUT_SECS: u64 = 30;
pub const CONFIG_FILE_NAME: &str = "cli.toml";

pub fn default_config_path() -> PathBuf {
    screen_spy_common::config_dir().join(CONFIG_FILE_NAME)
}

/// On-disk CLI config. Every key is optional; missing values take defaults.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CliConfig {
    pub server_url: String,
    pub token: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub timeout_secs: u64,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            server_url: DEFAULT_SERVER_URL.to_string(),
            token: None,
            ca_cert: None,
            client_cert: None,
            client_key: None,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

/// Fully resolved connection settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    pub server_url: String,
    pub token: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
    pub timeout_secs: u64,
    pub config_path: PathBuf,
}

impl Settings {
    /// Token for authenticated requests, or a clear error naming the ways to
    /// provide one. The token value is never echoed back.
    pub fn require_token(&self) -> Result<&str> {
        self.token
            .as_deref()
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no token configured: pass --token, set SCREEN_SPY_TOKEN, or run \
                     `screen-spy init --token ...`"
                )
            })
    }
}

fn clean(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Command-line overrides, kept together to keep [`resolve`] readable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    pub server: Option<String>,
    pub token: Option<String>,
    pub ca_cert: Option<PathBuf>,
    pub client_cert: Option<PathBuf>,
    pub client_key: Option<PathBuf>,
}

/// Resolve flags > environment > config file > defaults.
///
/// Environment values are passed in so precedence is testable without touching
/// the process environment.
pub fn resolve(
    config_path: PathBuf,
    config: CliConfig,
    cli: Overrides,
    env_server: Option<String>,
    env_token: Option<String>,
) -> Settings {
    let server_url = clean(cli.server)
        .or_else(|| clean(env_server))
        .or_else(|| clean(Some(config.server_url)))
        .unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let token = clean(cli.token)
        .or_else(|| clean(env_token))
        .or_else(|| clean(config.token));
    let timeout_secs = if config.timeout_secs == 0 {
        DEFAULT_TIMEOUT_SECS
    } else {
        config.timeout_secs
    };
    Settings {
        server_url,
        token,
        ca_cert: cli.ca_cert.or(config.ca_cert),
        client_cert: cli.client_cert.or(config.client_cert),
        client_key: cli.client_key.or(config.client_key),
        timeout_secs,
        config_path,
    }
}

/// Load a config, treating a missing file as defaults.
pub fn load_config(path: &Path) -> Result<CliConfig> {
    if !path.exists() {
        return Ok(CliConfig::default());
    }
    screen_spy_common::read_toml(path)
}

fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

/// Write a starter config. Refuses to overwrite unless `force`.
pub fn init_config(
    path: &Path,
    server_url: Option<&str>,
    token: Option<&str>,
    force: bool,
) -> Result<PathBuf> {
    if path.exists() && !force {
        bail!(
            "refusing to overwrite existing config {} (use --force)",
            path.display()
        );
    }
    let server =
        clean(server_url.map(str::to_string)).unwrap_or_else(|| DEFAULT_SERVER_URL.to_string());
    let token_line = match clean(token.map(str::to_string)) {
        Some(token) => format!("token = \"{}\"", toml_escape(&token)),
        None => "# token = \"paste the server's token here\"".to_string(),
    };
    let contents = format!(
        "# screen-spy CLI configuration\n\
         server_url = \"{}\"\n\
         {}\n\
         timeout_secs = {}\n\
         # HTTPS/mTLS: uncomment and point at PEM files.\n\
         # ca_cert = \"/path/to/ca.crt\"\n\
         # client_cert = \"/path/to/client.crt\"\n\
         # client_key = \"/path/to/client.key\"\n\
         #\n\
         # Create a private CA and a client identity:\n\
         #   screen-spy pki init-ca --name ca\n\
         #   screen-spy pki issue --name cli --ca ca --client\n",
        toml_escape(&server),
        token_line,
        DEFAULT_TIMEOUT_SECS
    );
    screen_spy_common::write_private_file(path, contents)?;
    Ok(path.to_path_buf())
}
