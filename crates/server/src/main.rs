use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use screen_spy_server::{
    build_media_server_config, build_mqtt_client_config, build_router, build_server_config, mqtt,
    onvif, ClientAuth, Hub, MediaConfig, MediaPlane, MqttConfig, OnvifConfig, TlsConfig,
};

const DEFAULT_BIND: &str = "0.0.0.0:8787";

#[derive(Debug, Parser)]
#[command(
    name = "screen-spy-server",
    version,
    about = "Control server for screen-spy agents: live view, capture control, segment retrieval"
)]
struct Args {
    /// Address to listen on (default 0.0.0.0:8787).
    #[arg(long)]
    bind: Option<String>,
    /// Shared bearer token. Overrides SCREEN_SPY_TOKEN and the config file.
    #[arg(long)]
    token: Option<String>,
    /// Path to server.toml (default: $XDG_CONFIG_HOME/screen-spy/server.toml).
    #[arg(long)]
    config: Option<PathBuf>,
    /// Write a starter config with a fresh token, then exit.
    #[arg(long)]
    init_config: bool,
    /// Print a signed arcly publish token for AGENT_ID and exit. Agents append
    /// it to the RTMP stream name or RTSP URI as `?token=...`.
    #[arg(long, value_name = "AGENT_ID")]
    mint_media_token: Option<String>,
    /// Print a signed, agent-scoped playback token for AGENT_ID and exit.
    /// Viewer-facing HLS/snapshot/RTSP URLs carry this token, never the master.
    #[arg(long, value_name = "AGENT_ID")]
    mint_playback_token: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(default)]
struct FileConfig {
    bind: Option<String>,
    token: Option<String>,
    mqtt: MqttConfig,
    media: MediaConfig,
    tls: TlsConfig,
    onvif: OnvifConfig,
}

fn default_config_path() -> PathBuf {
    screen_spy_common::config_dir().join("server.toml")
}

fn load_file(path: &Path) -> Result<FileConfig> {
    if !path.exists() {
        return Ok(FileConfig::default());
    }
    screen_spy_common::read_toml(path)
}

fn main() {
    if let Err(err) = real_main() {
        eprintln!("screen-spy-server: {err:#}");
        std::process::exit(1);
    }
}

fn real_main() -> Result<()> {
    let args = Args::parse();
    let config_path = args.config.clone().unwrap_or_else(default_config_path);

    if args.init_config {
        if config_path.exists() {
            bail!(
                "refusing to overwrite existing config {}",
                config_path.display()
            );
        }
        let token = args
            .token
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(screen_spy_common::new_token);
        let contents = format!(
            "# screen-spy control server\nbind = \"{}\"\ntoken = \"{}\"\n{}{}{}{}\n\
             #\n\
             # HTTPS/mTLS is opt-in. Generate a private CA and certificates:\n\
             #   screen-spy pki init-ca --name ca\n\
             #   screen-spy pki issue --name server --ca ca --server\n\
             #   screen-spy pki issue --name agent --ca ca --client\n\
             # then set [tls] enabled, cert, key, and (for mTLS) client_ca.\n",
            args.bind.as_deref().unwrap_or(DEFAULT_BIND),
            token,
            MqttConfig::example_toml(),
            MediaConfig::example_toml(),
            TlsConfig::example_toml(),
            OnvifConfig::example_toml()
        );
        screen_spy_common::write_private_file(&config_path, &contents)?;
        println!("wrote {}", config_path.display());
        println!("token: {token}");
        println!("Next: put the same token in each agent's agent.toml, then start both.");
        return Ok(());
    }

    let file_cfg = load_file(&config_path)?;
    let token = args
        .token
        .clone()
        .or_else(|| std::env::var("SCREEN_SPY_TOKEN").ok())
        .or(file_cfg.token.clone())
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .with_context(|| {
            format!(
                "no token configured; run `screen-spy-server --init-config --config {}` \
                 or pass --token / set SCREEN_SPY_TOKEN",
                config_path.display()
            )
        })?;
    if let Some(agent_id) = args.mint_media_token.as_deref() {
        if !screen_spy_media::valid_media_agent_id(agent_id) {
            bail!(
                "invalid agent id {agent_id:?}; expected [A-Za-z0-9._-]{{1,64}} \
                 not starting with a dot"
            );
        }
        let expires_at = screen_spy_common::now_ms() / 1000 + 3600;
        println!(
            "{}",
            screen_spy_media::mint_publish_token(&token, agent_id, expires_at)
        );
        return Ok(());
    }
    if let Some(agent_id) = args.mint_playback_token.as_deref() {
        if !screen_spy_media::valid_media_agent_id(agent_id) {
            bail!(
                "invalid agent id {agent_id:?}; expected [A-Za-z0-9._-]{{1,64}} \
                 not starting with a dot"
            );
        }
        let ttl = file_cfg.media.playback_token_ttl_secs;
        let now_secs = screen_spy_common::now_ms() / 1000;
        println!(
            "{}",
            screen_spy_media::mint_playback_token(&token, agent_id, ttl, now_secs)
        );
        return Ok(());
    }

    let bind = args
        .bind
        .clone()
        .or(file_cfg.bind.clone())
        .unwrap_or_else(|| DEFAULT_BIND.to_string());
    let mqtt = file_cfg.mqtt.clone();
    let media = file_cfg.media.clone();
    let tls = file_cfg.tls.clone();
    let onvif = file_cfg.onvif.clone();
    tls.validate()?;
    mqtt.validate()?;
    onvif.validate()?;
    media.validate()?;
    // A missing or invalid `[mqtt]` ca/cert/key file is a startup error, not a
    // silent retry loop: build the client TLS configuration once up front.
    if mqtt.enabled && mqtt.tls {
        build_mqtt_client_config(&mqtt).context("building [mqtt] TLS configuration")?;
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_ansi(false)
        .init();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime")?;
    runtime.block_on(serve(bind, token, config_path, mqtt, media, tls, onvif))
}

async fn serve(
    bind: String,
    token: String,
    config_path: PathBuf,
    mqtt_config: MqttConfig,
    media_config: MediaConfig,
    tls_config: TlsConfig,
    onvif_config: OnvifConfig,
) -> Result<()> {
    let hub = std::sync::Arc::new(Hub::new(token.clone()));
    let cancel = tokio_util::sync::CancellationToken::new();

    // One watcher owns the shared shutdown token: HTTP, MQTT, and the media
    // plane all stop together on SIGINT/SIGTERM.
    {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            screen_spy_common::shutdown_signal().await;
            cancel.cancel();
        });
    }

    // Record the media configuration even when disabled so the media routes can
    // answer 503 without mistaking it for a missing plane.
    hub.set_media_config(media_config.clone());

    let media = if media_config.enabled {
        let media_tls = if media_config.rtmps_bind.is_some() || media_config.rtsps_bind.is_some() {
            Some(
                build_media_server_config(&tls_config)
                    .context("building [media] TLS configuration from [tls].cert/key")?,
            )
        } else {
            None
        };
        let plane = MediaPlane::start(media_config.clone(), &token, cancel.clone(), media_tls)
            .context("starting live media plane")?;
        hub.set_media(plane.clone());
        // A listener bind fault happens inside the spawned task; give it a
        // moment to surface so startup failure is fatal rather than silent.
        tokio::time::sleep(Duration::from_millis(100)).await;
        if plane.failed() {
            bail!("live media plane failed to start (check the configured ports)");
        }
        Some(plane)
    } else {
        None
    };

    let mqtt_task = if mqtt_config.enabled {
        Some(mqtt::spawn(
            hub.clone(),
            mqtt_config.clone(),
            cancel.clone(),
        ))
    } else {
        None
    };
    let onvif_task = if onvif_config.enabled {
        Some(
            onvif::start(hub.clone(), onvif_config.clone(), cancel.clone())
                .await
                .context("starting ONVIF device")?,
        )
    } else {
        None
    };
    let app = build_router(hub.clone());

    if tls_config.enabled {
        let server_config = build_server_config(&tls_config)?;
        let listener =
            std::net::TcpListener::bind(&bind).with_context(|| format!("binding {bind}"))?;
        listener
            .set_nonblocking(true)
            .context("making the listener nonblocking")?;
        let local = listener.local_addr().context("reading bound address")?;
        info!(
            address = %local,
            config = %config_path.display(),
            scheme = "https",
            client_auth = ?tls_config.effective_client_auth(),
            min_version = ?tls_config.min_version,
            "screen-spy server listening (UI at https://<host>:<port>/?token=...; agents use wss://)"
        );
        if tls_config.effective_client_auth() == ClientAuth::Required {
            warn!(
                "client_auth = \"required\": HLS/Home Assistant consumers without a client \
                 certificate will be rejected; use \"optional\" or a TLS-terminating proxy for them"
            );
        }
        if media_config.enabled {
            if media_config.rtmps_bind.is_none() && media_config.rtsps_bind.is_none() {
                warn!(
                    "RTSP remains plaintext on its configured port; only the control plane and HLS \
                     use TLS"
                );
            } else {
                info!(
                    "live media uses TLS listeners (RTMPS/RTSPS); plaintext RTMP/RTSP ports \
                     remain available unless firewalled"
                );
            }
        }
        if bind.starts_with("0.0.0.0") {
            warn!(
                "listening on all interfaces; keep the token private and use a trusted LAN or VPN"
            );
        }
        let handle = axum_server::Handle::new();
        {
            let handle = handle.clone();
            let shutdown = cancel.clone();
            tokio::spawn(async move {
                shutdown.cancelled().await;
                handle.graceful_shutdown(Some(Duration::from_secs(5)));
            });
        }
        axum_server::from_tcp_rustls(
            listener,
            axum_server::tls_rustls::RustlsConfig::from_config(server_config),
        )
        .context("creating the TLS server")?
        .handle(handle)
        .serve(app.into_make_service())
        .await
        .context("serving HTTPS/WebSocket traffic")?;
    } else {
        let listener = tokio::net::TcpListener::bind(&bind)
            .await
            .with_context(|| format!("binding {bind}"))?;
        let local = listener.local_addr().context("reading bound address")?;
        info!(
            address = %local,
            config = %config_path.display(),
            scheme = "http",
            "screen-spy server listening (UI at http://<host>:<port>/?token=...)"
        );
        if bind.starts_with("0.0.0.0") {
            warn!(
                "listening on all interfaces; keep the token private and use a trusted LAN or VPN"
            );
        }
        let http_shutdown = cancel.clone();
        axum::serve(listener, app)
            .with_graceful_shutdown(async move { http_shutdown.cancelled().await })
            .await
            .context("serving HTTP/WebSocket traffic")?;
    }

    // Let the bridge publish offline availability while the broker link is
    // still up, then stop it.
    cancel.cancel();
    if let Some(task) = mqtt_task {
        if tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .is_err()
        {
            warn!("mqtt bridge did not stop promptly");
        }
    }
    if let Some(task) = onvif_task {
        if tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .is_err()
        {
            warn!("onvif device did not stop promptly");
        }
    }
    if let Some(plane) = media {
        plane.join().await;
        if plane.failed() {
            bail!("live media plane stopped with an error");
        }
    }
    info!("screen-spy server stopped");
    Ok(())
}
