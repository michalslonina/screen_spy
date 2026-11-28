use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::RootCertStore;
use screen_spy_proto::{
    file_chunk_frame, file_end_frame, AgentMsg, Command, ServerMsg, FILE_CHUNK_SIZE,
    HEARTBEAT_SECS, MAX_SEGMENT_BYTES,
};
use serde::Serialize;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::Connector;
use tracing::{info, warn};

use crate::config::{Config, TlsConfig};
use crate::state::Shared;
use crate::util::now_ms;

type AgentSocket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn load_certificates(path: &std::path::Path) -> Result<Vec<CertificateDer<'static>>> {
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

fn load_private_key(path: &std::path::Path) -> Result<PrivateKeyDer<'static>> {
    let data = std::fs::read(path)
        .with_context(|| format!("reading TLS private key {}", path.display()))?;
    let mut reader = &data[..];
    rustls_pemfile::private_key(&mut reader)
        .with_context(|| format!("parsing TLS private key {}", path.display()))?
        .with_context(|| format!("no private key found in {}", path.display()))
}

/// Build a rustls client configuration for `wss://` from `[tls]`. Never falls
/// back to system roots: the configured CA is the only trust anchor.
fn client_config(tls: &TlsConfig) -> Result<Arc<rustls::ClientConfig>> {
    let ca_path = tls
        .ca_cert
        .as_deref()
        .context("wss:// requires tls.ca_cert")?;
    let mut roots = RootCertStore::empty();
    let (added, ignored) = roots.add_parsable_certificates(load_certificates(ca_path)?);
    if added == 0 {
        bail!(
            "no usable CA certificates in {} ({ignored} ignored)",
            ca_path.display()
        );
    }
    let builder = rustls::ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .context("selecting TLS protocol versions")?
        .with_root_certificates(roots);
    let builder = match (&tls.client_cert, &tls.client_key) {
        (Some(cert_path), Some(key_path)) => {
            let certs = load_certificates(cert_path)?;
            let key = load_private_key(key_path)?;
            builder
                .with_client_auth_cert(certs, key)
                .context("installing the client certificate and key")?
        }
        (None, None) => builder.with_no_client_auth(),
        _ => bail!(
            "wss:// client identity is incomplete: set both tls.client_cert and tls.client_key"
        ),
    };
    Ok(Arc::new(builder))
}

async fn connect(
    cfg: &Config,
) -> Result<(
    AgentSocket,
    tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>>,
)> {
    if cfg.server_url.starts_with("wss://") {
        let tls = client_config(&cfg.tls)?;
        tokio_tungstenite::connect_async_tls_with_config(
            &cfg.server_url,
            None,
            false,
            Some(Connector::Rustls(tls)),
        )
        .await
        .with_context(|| {
            format!(
                "connecting to {} over TLS (check tls.ca_cert and the client identity)",
                cfg.server_url
            )
        })
    } else {
        tokio_tungstenite::connect_async(&cfg.server_url)
            .await
            .with_context(|| format!("connecting to {}", cfg.server_url))
    }
}

/// Reconnecting control-plane client. The agent dials out, so the kids'
/// laptops need no open ports.
pub async fn run(state: Arc<Shared>, cfg: Config) {
    let mut backoff = Duration::from_secs(1);
    while state.running.load(Ordering::Relaxed) {
        match connect_once(state.clone(), &cfg).await {
            Ok(()) => {
                info!("control connection closed");
                backoff = Duration::from_secs(1);
            }
            Err(err) => {
                warn!(error = %format!("{err:#}"), "control connection failed");
            }
        }
        state.stop_live();
        if !state.running.load(Ordering::Relaxed) {
            break;
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
    info!("control client stopped");
}

async fn connect_once(state: Arc<Shared>, cfg: &Config) -> Result<()> {
    let (ws, _response) = connect(cfg).await?;
    let (mut sink, mut stream) = ws.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(256);

    let writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
    });

    let hello = AgentMsg::Hello {
        agent_id: state.agent_id.clone(),
        token: cfg.token.clone(),
        hostname: state.hostname.clone(),
        os: state.os.clone(),
        version: state.version.clone(),
        capabilities: state.capabilities.clone(),
        display_name: Some(state.display_name.clone()),
    };
    send_json(&out_tx, &hello).await?;
    info!(server = %cfg.server_url, "sent hello");

    let first = timeout(Duration::from_secs(10), stream.next())
        .await
        .context("timed out waiting for the server welcome")?
        .context("server closed the connection before welcome")??;
    match first {
        Message::Text(text) => match serde_json::from_str::<ServerMsg>(&text)? {
            ServerMsg::Welcome { .. } => {
                info!(agent = %state.agent_id, "control server accepted the agent")
            }
            ServerMsg::Goodbye { reason } => bail!("server refused the connection: {reason}"),
            other => bail!("unexpected first message from server: {other:?}"),
        },
        other => bail!("unexpected first frame from server: {other:?}"),
    }

    send_json(
        &out_tx,
        &AgentMsg::Status {
            status: state.status(),
        },
    )
    .await?;

    let mut live_rx = state.live_tx.subscribe();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(HEARTBEAT_SECS));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    'session: loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                if send_json(&out_tx, &AgentMsg::Status { status: state.status() }).await.is_err() {
                    break 'session;
                }
            }
            packet = live_rx.recv() => {
                match packet {
                    Ok(frame) => {
                        if out_tx.send(Message::binary(frame)).await.is_err() {
                            break 'session;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        warn!(dropped, "live frames dropped for a slow control link");
                    }
                    Err(broadcast::error::RecvError::Closed) => break 'session,
                }
            }
            incoming = stream.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let parsed: ServerMsg = match serde_json::from_str(&text) {
                            Ok(msg) => msg,
                            Err(err) => {
                                warn!(error = %err, "unparseable server message");
                                continue;
                            }
                        };
                        match parsed {
                            ServerMsg::Command { id, command } => {
                                let reply = handle_command(&state, id, command, out_tx.clone()).await;
                                if send_json(&out_tx, &reply).await.is_err() {
                                    break 'session;
                                }
                            }
                            ServerMsg::Ping { ts_ms } => {
                                let _ = send_json(&out_tx, &AgentMsg::Pong { ts_ms }).await;
                            }
                            ServerMsg::Goodbye { reason } => {
                                info!(%reason, "server asked the agent to disconnect");
                                break 'session;
                            }
                            ServerMsg::Welcome { .. } => {}
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if out_tx.send(Message::Pong(payload)).await.is_err() {
                            break 'session;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break 'session,
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        warn!(error = %err, "control websocket read failed");
                        break 'session;
                    }
                }
            }
        }
    }

    drop(out_tx);
    let _ = timeout(Duration::from_secs(2), writer).await;
    state.stop_live();
    Ok(())
}

async fn send_json<T: Serialize>(tx: &mpsc::Sender<Message>, msg: &T) -> Result<()> {
    let text = serde_json::to_string(msg)?;
    tx.send(Message::text(text))
        .await
        .map_err(|_| anyhow::anyhow!("control writer stopped"))
}

async fn handle_command(
    state: &Arc<Shared>,
    id: u64,
    command: Command,
    out_tx: mpsc::Sender<Message>,
) -> AgentMsg {
    let announce_media = matches!(&command, Command::StartMedia { .. } | Command::StopMedia);
    let result = apply_command(state, command, out_tx.clone()).await;
    let reply = match result {
        Ok(data) => AgentMsg::Response {
            id,
            ok: true,
            error: None,
            data,
        },
        Err(err) => AgentMsg::Response {
            id,
            ok: false,
            error: Some(format!("{err:#}")),
            data: None,
        },
    };
    if announce_media {
        // Publish the new media status immediately rather than waiting for the
        // next heartbeat; the server caches it for HTTP callers.
        let _ = send_json(
            &out_tx,
            &AgentMsg::Status {
                status: state.status(),
            },
        )
        .await;
    }
    reply
}

async fn apply_command(
    state: &Arc<Shared>,
    command: Command,
    out_tx: mpsc::Sender<Message>,
) -> Result<Option<serde_json::Value>> {
    match command {
        Command::Status => Ok(Some(serde_json::to_value(state.status())?)),

        Command::SetCapture {
            fps,
            crf,
            width,
            paused,
        } => {
            let mut settings = state.capture_settings();
            let old = settings.clone();
            if let Some(fps) = fps {
                settings.fps = fps.clamp(0.2, 5.0);
            }
            if let Some(crf) = crf {
                settings.crf = crf.clamp(10, 63);
            }
            if let Some(width) = width {
                settings.width = width.clamp(320, 3840);
            }
            if let Some(paused) = paused {
                settings.paused = paused;
            }
            if settings.needs_restart(&old) || settings.paused != old.paused {
                state.restart.store(true, Ordering::SeqCst);
            }
            *state.settings.write().unwrap() = settings;
            let _ = state.store.add_event(
                now_ms(),
                "info",
                &format!(
                    "capture settings: fps={} crf={} width={} paused={}",
                    state.capture_settings().fps,
                    state.capture_settings().crf,
                    state.capture_settings().width,
                    state.capture_settings().paused
                ),
            );
            Ok(Some(serde_json::to_value(state.status())?))
        }

        Command::StartLive {
            fps,
            max_width,
            jpeg_quality,
            audio,
        } => {
            let limits = &state.live_config;
            let settings = crate::state::LiveSettings {
                fps: fps.clamp(0.5, limits.max_fps.max(1.0)),
                max_width: max_width.clamp(320, limits.max_width.max(320)),
                jpeg_quality: jpeg_quality.clamp(10, 95),
                audio: audio && state.audio_available.load(Ordering::Relaxed),
            };
            let _ = state.store.add_event(
                now_ms(),
                "info",
                &format!(
                    "live stream requested: fps={} width={} audio={}",
                    settings.fps, settings.max_width, settings.audio
                ),
            );
            state.set_live(settings);
            Ok(Some(serde_json::to_value(state.status())?))
        }

        Command::StopLive => {
            state.stop_live();
            let _ = state
                .store
                .add_event(now_ms(), "info", "live stream stopped");
            Ok(Some(serde_json::to_value(state.status())?))
        }

        Command::ListSegments { limit } => {
            let segments = state.store.list_segments(limit.clamp(1, 1000))?;
            Ok(Some(serde_json::to_value(segments)?))
        }

        Command::GetLogs { lines } => {
            let lines = state.logs.tail(lines.clamp(1, 2000));
            Ok(Some(serde_json::json!({ "lines": lines })))
        }

        Command::FetchSegment { name, transfer_id } => {
            let Some((path, bytes)) = state.store.find_segment(&name)? else {
                bail!("segment {name:?} not found");
            };
            if bytes > MAX_SEGMENT_BYTES {
                bail!("segment is too large to transfer ({bytes} bytes)");
            }
            spawn_transfer(out_tx, path, transfer_id);
            Ok(Some(serde_json::json!({
                "transfer_id": transfer_id,
                "size": bytes
            })))
        }

        Command::SetRetention { days, max_bytes } => {
            let mut retention = state.retention.read().unwrap().clone();
            if let Some(days) = days {
                retention.days = days.clamp(1, 3650);
            }
            if let Some(max_bytes) = max_bytes {
                retention.max_bytes =
                    max_bytes.clamp(100 * 1024 * 1024, 4 * 1024 * 1024 * 1024 * 1024);
            }
            *state.retention.write().unwrap() = retention.clone();
            let removed = state
                .store
                .sweep(retention.days, retention.max_bytes, now_ms())?;
            let _ = state.store.add_event(
                now_ms(),
                "info",
                &format!(
                    "retention set: days={} max_bytes={} (removed {})",
                    retention.days,
                    retention.max_bytes,
                    removed.len()
                ),
            );
            Ok(Some(serde_json::json!({
                "days": retention.days,
                "max_bytes": retention.max_bytes,
                "removed": removed
            })))
        }

        Command::Screenshot { max_width, quality } => {
            let limits = &state.snapshot_config;
            let max_width = max_width.unwrap_or(limits.max_width).clamp(320, 2560);
            let quality = quality.unwrap_or(limits.quality).clamp(10, 95);
            let timeout_ms = limits.timeout_ms.clamp(100, 10_000);

            // Arm the request, then poll for a still carrying at least this
            // request sequence. The capture thread wakes within ~50 ms even
            // while paused or between 1 fps archival frames.
            let request_seq = state.request_snapshot(max_width, quality);
            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let snapshot = loop {
                if let Some(snapshot) = state.latest_snapshot_for(request_seq) {
                    break snapshot;
                }
                if Instant::now() >= deadline {
                    bail!("snapshot timed out after {timeout_ms} ms");
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };

            let _ = state.store.add_event(
                now_ms(),
                "info",
                &format!(
                    "snapshot {}x{} ({} bytes)",
                    snapshot.width,
                    snapshot.height,
                    snapshot.jpeg.len()
                ),
            );
            Ok(Some(serde_json::json!({
                "jpeg_base64": BASE64.encode(&snapshot.jpeg),
                "ts_ms": snapshot.ts_ms,
                "width": snapshot.width,
                "height": snapshot.height,
            })))
        }

        Command::StartMedia {
            publish_url,
            fps,
            max_width,
            bitrate_kbps,
            audio,
        } => {
            if !state.capabilities.media {
                bail!("media publishing is unavailable on this agent (ffmpeg not found)");
            }
            crate::media::validate_publish_url(&publish_url, &state.agent_id)?;
            let settings = crate::state::MediaSettings {
                fps: fps.clamp(1.0, 30.0),
                max_width: max_width.clamp(320, 3840),
                bitrate_kbps: bitrate_kbps.clamp(200, 20_000),
                audio: audio && state.media_config.audio,
            };
            let start_state = state.clone();
            let requested = settings.clone();
            tokio::task::spawn_blocking(move || {
                crate::media::start(&start_state, publish_url, settings)
            })
            .await
            .context("media start task failed")??;
            let _ = state.store.add_event(
                now_ms(),
                "info",
                &format!(
                    "media start requested: fps={} width={} bitrate={}kbps audio={}",
                    requested.fps, requested.max_width, requested.bitrate_kbps, requested.audio
                ),
            );
            Ok(Some(serde_json::to_value(state.status())?))
        }

        Command::StopMedia => {
            let stop_state = state.clone();
            tokio::task::spawn_blocking(move || crate::media::stop(&stop_state))
                .await
                .context("media stop task failed")?;
            let _ = state
                .store
                .add_event(now_ms(), "info", "media publisher stopped");
            Ok(Some(serde_json::to_value(state.status())?))
        }
    }
}

fn spawn_transfer(out_tx: mpsc::Sender<Message>, path: PathBuf, transfer_id: u64) {
    tokio::spawn(async move {
        use tokio::io::AsyncReadExt;
        let mut file = match tokio::fs::File::open(&path).await {
            Ok(file) => file,
            Err(err) => {
                warn!(error = %err, path = %path.display(), "segment transfer open failed");
                let _ = out_tx
                    .send(Message::binary(file_end_frame(transfer_id, true)))
                    .await;
                return;
            }
        };
        let mut buf = vec![0u8; FILE_CHUNK_SIZE];
        let mut seq: u32 = 0;
        loop {
            match file.read(&mut buf).await {
                Ok(0) => {
                    let _ = out_tx
                        .send(Message::binary(file_end_frame(transfer_id, false)))
                        .await;
                    break;
                }
                Ok(n) => {
                    let frame = file_chunk_frame(transfer_id, seq, &buf[..n]);
                    seq = seq.wrapping_add(1);
                    if out_tx.send(Message::binary(frame)).await.is_err() {
                        break;
                    }
                }
                Err(err) => {
                    warn!(error = %err, path = %path.display(), "segment transfer read failed");
                    let _ = out_tx
                        .send(Message::binary(file_end_frame(transfer_id, true)))
                        .await;
                    break;
                }
            }
        }
        info!(transfer_id, path = %path.display(), "segment transfer finished");
    });
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;
    use screen_spy_proto::{AgentMsg, Capabilities, ServerMsg};
    use screen_spy_server::config::ClientAuth;
    use screen_spy_server::tls::test_support::{generate, spawn};

    fn temp_dir(tag: &str) -> PathBuf {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-agent-tls-{tag}-{}-{nonce}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn hello(token: &str) -> AgentMsg {
        AgentMsg::Hello {
            agent_id: "tls-test".into(),
            token: token.into(),
            hostname: "tls-test".into(),
            os: "test".into(),
            version: "0".into(),
            capabilities: Capabilities::default(),
            display_name: None,
        }
    }

    /// Connect over the configured scheme, send Hello, and require Welcome.
    fn handshake(config: &Config) -> Result<()> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (mut ws, _) = connect(config).await?;
            ws.send(Message::text(serde_json::to_string(&hello(&config.token))?))
                .await?;
            let message = timeout(Duration::from_secs(10), ws.next())
                .await
                .context("timed out waiting for the welcome")?
                .context("server closed before welcome")?
                .context("reading the welcome")?;
            match message {
                Message::Text(text) => match serde_json::from_str::<ServerMsg>(&text)? {
                    ServerMsg::Welcome { .. } => Ok(()),
                    other => bail!("unexpected first message: {other:?}"),
                },
                other => bail!("unexpected first frame: {other:?}"),
            }
        })
    }

    fn config(addr: std::net::SocketAddr, tls: TlsConfig) -> Config {
        Config {
            token: "secret".into(),
            server_url: format!("wss://127.0.0.1:{}/agent", addr.port()),
            tls,
            ..Config::default()
        }
    }

    fn ca_only(pki: &screen_spy_server::tls::test_support::TestPki) -> TlsConfig {
        TlsConfig {
            ca_cert: Some(pki.ca_cert.clone()),
            ..TlsConfig::default()
        }
    }

    fn with_identity(pki: &screen_spy_server::tls::test_support::TestPki) -> TlsConfig {
        TlsConfig {
            ca_cert: Some(pki.ca_cert.clone()),
            client_cert: Some(pki.client_cert.clone()),
            client_key: Some(pki.client_key.clone()),
        }
    }

    fn assert_tls_error(error: &anyhow::Error) {
        let text = format!("{error:#}").to_lowercase();
        assert!(
            text.contains("tls")
                || text.contains("certificate")
                || text.contains("handshake")
                || text.contains("alert"),
            "expected a TLS failure, got: {text}"
        );
    }

    #[cfg_attr(test, test)]
    fn wss_hello_works_with_required_and_ca_only_modes() {
        let dir = temp_dir("modes");
        let pki = generate(&dir, &["localhost"]).unwrap();

        // mTLS required: CA plus the client identity.
        let required = spawn(
            Arc::new(screen_spy_server::Hub::new("secret".into())),
            pki.tls_config(ClientAuth::Required),
        );
        handshake(&config(required, with_identity(&pki))).unwrap();

        // The same server rejects a CA-only client.
        let error = handshake(&config(required, ca_only(&pki))).unwrap_err();
        assert_tls_error(&error);

        // client_auth = none: CA-only is enough.
        let plain = spawn(
            Arc::new(screen_spy_server::Hub::new("secret".into())),
            pki.tls_config(ClientAuth::None),
        );
        handshake(&config(plain, ca_only(&pki))).unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(test, test)]
    fn wss_rejects_a_wrong_ca_and_missing_configuration() {
        let dir = temp_dir("wrong-ca");
        let pki = generate(&dir.join("server"), &["localhost"]).unwrap();
        let other = generate(&dir.join("other"), &["localhost"]).unwrap();
        let addr = spawn(
            Arc::new(screen_spy_server::Hub::new("secret".into())),
            pki.tls_config(ClientAuth::None),
        );

        // A CA that did not sign the server certificate is rejected.
        let wrong = config(addr, ca_only(&other));
        let error = handshake(&wrong).unwrap_err();
        assert_tls_error(&error);

        // wss without a CA fails before any connection is attempted.
        let missing = config(addr, TlsConfig::default());
        let error = handshake(&missing).unwrap_err().to_string();
        assert!(error.contains("tls.ca_cert"), "unexpected error: {error}");

        // A partial client identity is refused rather than ignored.
        let partial = config(
            addr,
            TlsConfig {
                ca_cert: Some(pki.ca_cert.clone()),
                client_cert: Some(pki.client_cert.clone()),
                client_key: None,
            },
        );
        let error = handshake(&partial).unwrap_err().to_string();
        assert!(error.contains("client_key"), "unexpected error: {error}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "wss_hello_works_with_required_and_ca_only_modes",
                wss_hello_works_with_required_and_ca_only_modes,
            ),
            (
                "wss_rejects_a_wrong_ca_and_missing_configuration",
                wss_rejects_a_wrong_ca_and_missing_configuration,
            ),
        ]
    }
}
