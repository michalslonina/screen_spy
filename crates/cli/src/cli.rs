//! Command-line surface.

use std::net::IpAddr;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

#[derive(Debug, Clone, Parser)]
#[command(
    name = "screen-spy",
    version,
    about = "Command-line client for the screen-spy control server"
)]
pub struct Cli {
    /// Control server base URL (default http://127.0.0.1:8787).
    /// Must precede the subcommand; `pki issue --server` is a certificate flag.
    #[arg(long, value_name = "URL")]
    pub server: Option<String>,
    /// Shared bearer token. Prefer SCREEN_SPY_TOKEN or the config file.
    #[arg(long, global = true, value_name = "TOKEN")]
    pub token: Option<String>,
    /// Path to cli.toml (default: $XDG_CONFIG_HOME/screen-spy/cli.toml).
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// CA certificate (PEM) for HTTPS. Overrides cli.toml.
    #[arg(long, global = true, value_name = "FILE")]
    pub ca_cert: Option<PathBuf>,
    /// Client certificate (PEM) for mTLS. Overrides cli.toml.
    #[arg(long, global = true, value_name = "FILE")]
    pub client_cert: Option<PathBuf>,
    /// Client private key (PEM) for mTLS. Overrides cli.toml.
    #[arg(long, global = true, value_name = "FILE")]
    pub client_key: Option<PathBuf>,
    /// Print raw JSON instead of the default table.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Subcommand)]
pub enum Command {
    /// Write a starter cli.toml.
    Init {
        /// Overwrite an existing config.
        #[arg(long)]
        force: bool,
    },
    /// Generate an Ed25519 keypair and self-signed certificate.
    Keygen {
        /// Base name for <name>.key and <name>.crt.
        #[arg(long, value_name = "NAME")]
        name: String,
    },
    /// Manage a private CA and issue leaf certificates.
    Pki {
        #[command(subcommand)]
        action: PkiAction,
    },
    /// Server liveness, version, agent count, and uptime.
    Health,
    /// List connected agents.
    Agents,
    /// Show one agent's status.
    Status {
        /// Agent id.
        agent: String,
    },
    /// Save a JPEG still.
    Snapshot {
        /// Agent id.
        agent: String,
        /// Maximum width in pixels.
        #[arg(long, value_name = "N")]
        max_width: Option<u32>,
        /// JPEG quality (clamped by the agent).
        #[arg(long, value_name = "N")]
        quality: Option<u8>,
        /// Output file, or `-` for stdout.
        #[arg(short = 'o', long = "output", value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// List an agent's archived segments.
    Segments {
        /// Agent id.
        agent: String,
        /// Maximum number of segments.
        #[arg(long, value_name = "N")]
        limit: Option<usize>,
    },
    /// Show an agent's recent log lines.
    Logs {
        /// Agent id.
        agent: String,
        /// Number of lines.
        #[arg(long, value_name = "N")]
        lines: Option<usize>,
    },
    /// Download one archived segment.
    Download {
        /// Agent id.
        agent: String,
        /// Segment filename from `segments`.
        segment: String,
        /// Output file, or `-` for stdout.
        #[arg(short = 'o', long = "output", value_name = "FILE")]
        output: Option<PathBuf>,
    },
    /// POST an arbitrary command JSON to an agent.
    Command {
        /// Agent id.
        agent: String,
        /// Command JSON, e.g. '{"action":"status"}'.
        #[arg(value_name = "JSON")]
        payload: String,
    },
    /// Start or stop the low-rate WebSocket live stream.
    Live {
        #[command(subcommand)]
        action: LiveAction,
    },
    /// Inspect or control the H.264/AAC RTMP publisher.
    Media {
        #[command(subcommand)]
        action: MediaAction,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum LiveAction {
    /// Start live view.
    Start {
        /// Agent id.
        agent: String,
        /// Frames per second.
        #[arg(long, value_name = "N")]
        fps: Option<f32>,
        /// Maximum frame width.
        #[arg(long, value_name = "N")]
        width: Option<u32>,
        /// JPEG quality.
        #[arg(long, value_name = "N")]
        quality: Option<u8>,
        /// Request live audio.
        #[arg(long)]
        audio: bool,
    },
    /// Stop live view.
    Stop {
        /// Agent id.
        agent: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum MediaAction {
    /// Show HLS/RTSP URLs, audio flags, and publisher state.
    Info {
        /// Agent id.
        agent: String,
    },
    /// Start the agent's RTMP publisher.
    Start {
        /// Agent id.
        agent: String,
        /// Frames per second (clamped 1-30).
        #[arg(long, value_name = "N")]
        fps: Option<f32>,
        /// Maximum width (clamped 320-3840).
        #[arg(long, value_name = "N")]
        width: Option<u32>,
        /// Video bitrate in kbit/s (clamped 200-20000).
        #[arg(long, value_name = "N")]
        bitrate: Option<u32>,
        /// Publish video only.
        #[arg(long)]
        no_audio: bool,
    },
    /// Stop the agent's RTMP publisher.
    Stop {
        /// Agent id.
        agent: String,
    },
}

#[derive(Debug, Clone, Subcommand)]
pub enum PkiAction {
    /// Create a self-signed Ed25519 CA: <name>.key (0600) and <name>.crt.
    InitCa {
        /// CA base name (default `ca`).
        #[arg(long, value_name = "NAME", default_value = "ca")]
        name: String,
        /// Output directory (default: the screen-spy config directory).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
    /// Issue a server or client certificate signed by the CA.
    Issue {
        /// Base name for <name>.key and <name>.crt.
        #[arg(long, value_name = "NAME")]
        name: String,
        /// CA base name under --dir, or a path to <ca>.crt (its sibling .key is used).
        #[arg(long, value_name = "NAME_OR_PATH")]
        ca: String,
        /// Issue a server certificate (serverAuth).
        #[arg(long = "server")]
        server_cert: bool,
        /// Issue a client certificate (clientAuth).
        #[arg(long)]
        client: bool,
        /// DNS subject alternative name (repeatable).
        #[arg(long = "san", value_name = "DNS")]
        san: Vec<String>,
        /// IP subject alternative name (repeatable).
        #[arg(long = "san-ip", value_name = "IP")]
        san_ip: Vec<IpAddr>,
        /// Output directory (default: the screen-spy config directory).
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
    /// Print a certificate's subject, SANs, validity, and SHA-256 fingerprint.
    Show {
        /// Path to a certificate (PEM).
        #[arg(long, value_name = "FILE")]
        cert: PathBuf,
    },
}
