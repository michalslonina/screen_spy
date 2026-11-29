//! Server-side live media plane: RTMP ingest, HLS packaging, RTSP egress.
//!
//! arcly-stream 0.8.3 is pinned exactly: the phase-9 media gate proved that
//! version. One [`Engine`] serves RTMP publish; a separate [`RtspServer`] shares
//! the same cancellation token; a supervisor polls the engine's live registry
//! every 250 ms and attaches exactly one HLS packager per live stream.
//!
//! This crate deliberately contains no HTTP server. The control server serves
//! the HLS files from [`MediaPlane::hls_dir`] through an authenticated route.
//!
//! **Known arcly limits (0.8.3):** RTSP ANNOUNCE ingest is still video-only.
//! RTSP egress carries H.264 + AAC through the vendored fork
//! (`vendor/arcly-stream`). RTSP playback is gated by an `EgressGate` that
//! requires either the server shared token (constant-time, the admin path) or
//! a signed per-agent token minted with [`mint_playback_token`]. Playback URLs
//! handed to viewers — HLS, RTSP, and snapshot — carry the signed agent-scoped
//! form, never the master token. HLS output is H.264 + AAC when the publisher
//! sends AAC over RTMP.

#[cfg(feature = "webrtc")]
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
#[cfg(feature = "webrtc")]
use std::sync::atomic::AtomicU64;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use arcly_stream::auth::EgressGate;
use arcly_stream::inbound::IngestContext;
use arcly_stream::packager::{HlsSegmenter, MpegTsMuxer};
use arcly_stream::protocol::rtmp::RtmpHandler;
use arcly_stream::protocol::rtsp::RtspServer;
#[cfg(feature = "webrtc")]
use arcly_stream::protocol::webrtc::{parse_trickle, DtlsSrtpTransport, WhepEndpoint};
use arcly_stream::storage::FsStorage;
#[cfg(feature = "webrtc")]
use arcly_stream::StreamError;
use arcly_stream::{AppSpec, Engine, PlaybackRegistry, StreamKey, TokenAuthenticator};
#[cfg(feature = "webrtc")]
use arcly_stream_webrtc::Str0mTransport;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

mod supervisor;
pub use supervisor::Supervisor;

/// Application name every live stream is published under.
pub const APP_NAME: &str = "live";
pub const DEFAULT_RTMP_BIND: &str = "0.0.0.0:1935";
pub const DEFAULT_RTSP_BIND: &str = "0.0.0.0:8554";
/// HTTP prefix the control server serves HLS from.
pub const HLS_ROUTE_PREFIX: &str = "/media/hls";
/// HLS target segment length, seconds.
pub const HLS_TARGET_SECS: u64 = 2;
/// Segments retained in the live playlist.
pub const HLS_WINDOW: usize = 5;
/// Registry poll interval.
pub const SUPERVISOR_POLL: Duration = Duration::from_millis(250);
const TASK_JOIN_TIMEOUT: Duration = Duration::from_secs(5);

/// Default HLS output root: `<user data dir>/screen-spy/hls`.
pub fn default_hls_dir() -> PathBuf {
    screen_spy_common::data_dir().join("hls")
}

/// Live media plane configuration (`[media]` in `server.toml`).
///
/// Disabled by default; enabling it binds the RTMP and RTSP ports. Both binds
/// default to all interfaces, matching the server's own bind policy: firewall
/// them to a trusted LAN/VPN.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct MediaConfig {
    pub enabled: bool,
    /// Plaintext RTMP ingest port. Serves `rtmp://`; always bound when the
    /// plane is enabled.
    pub rtmp_bind: String,
    /// Plaintext RTSP egress/ingest port. Serves `rtsp://`; always bound when
    /// the plane is enabled.
    pub rtsp_bind: String,
    /// Optional TLS RTMP ingest port (`rtmps://`). When set, this port serves
    /// RTMP over TLS and refuses plaintext RTMP. `rtmp_bind` keeps serving
    /// plaintext RTMP; firewall it if only RTMPS is wanted.
    pub rtmps_bind: Option<String>,
    /// Optional TLS RTSP egress port (`rtsps://`). When set, this port serves
    /// RTSP over TLS and refuses plaintext RTSP. `rtsp_bind` keeps serving
    /// plaintext RTSP (what ffmpeg and Home Assistant consume).
    pub rtsps_bind: Option<String>,
    pub hls_dir: PathBuf,
    /// Public origin for HLS/snapshot links, e.g. `https://screen-spy.lan`.
    /// When absent, the media endpoint returns relative HLS paths.
    pub public_base_url: Option<String>,
    /// Public RTSP origin, e.g. `rtsp://screen-spy.lan:8554`. When absent, the
    /// media endpoint derives a URL from `rtsp_bind`.
    pub public_rtsp_url: Option<String>,
    /// Public RTMP origin agents publish to, e.g. `rtmp://screen-spy.lan:1935`.
    /// When absent, `publish_url` derives one from `rtmp_bind` and the request
    /// `Host` header.
    pub public_rtmp_url: Option<String>,
    /// Public RTMPS origin agents publish to, e.g.
    /// `rtmps://screen-spy.lan:1936`. Used when `rtmps_bind` is set; when
    /// absent, `publish_url` derives one from `rtmps_bind`.
    pub public_rtmps_url: Option<String>,
    /// Lifetime of server-minted RTSP playback tokens, in seconds. `0` (the
    /// default) mints tokens that never expire, so a Home Assistant Generic
    /// Camera URL copied once keeps working. A positive value mints tokens
    /// that expire that many seconds after minting; the user must re-copy the
    /// URL after expiry. Revoking a non-expiring token means rotating the
    /// server token, since those URLs carry no expiry deadline.
    pub playback_token_ttl_secs: u64,
    /// Enable WHEP (WebRTC) live playback. Requires a build with the `webrtc`
    /// cargo feature; without it, `MediaPlane::start` fails rather than silently
    /// serving nothing.
    pub webrtc_enabled: bool,
    /// Host address the per-session WHEP UDP socket binds to and advertises as
    /// its ICE candidate. Required when `webrtc_enabled`; must be an address a
    /// viewer can reach (`127.0.0.1` only for a same-host viewer).
    pub webrtc_bind_ip: Option<String>,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            rtmp_bind: DEFAULT_RTMP_BIND.to_string(),
            rtsp_bind: DEFAULT_RTSP_BIND.to_string(),
            rtmps_bind: None,
            rtsps_bind: None,
            hls_dir: default_hls_dir(),
            public_base_url: None,
            public_rtsp_url: None,
            public_rtmp_url: None,
            public_rtmps_url: None,
            playback_token_ttl_secs: 0,
            webrtc_enabled: false,
            webrtc_bind_ip: None,
        }
    }
}

impl MediaConfig {
    /// Validate the `[media]` token settings. A non-zero
    /// `playback_token_ttl_secs` must be representable as a future Unix
    /// timestamp when added to the current wall clock; a value that would
    /// overflow the token's expiry field is a startup error.
    pub fn validate(&self) -> Result<()> {
        validate_playback_token_ttl(self.playback_token_ttl_secs)
    }

    /// Commented `[media]` example for `server.toml`. The table is disabled by
    /// default; uncomment it to run the live plane.
    pub fn example_toml() -> String {
        format!(
            r#"
# [media]                    # live H.264/AAC plane; off by default
# enabled = false
# rtmp_bind = "{DEFAULT_RTMP_BIND}"     # plaintext RTMP ingest (rtmp://)
# rtsp_bind = "{DEFAULT_RTSP_BIND}"     # plaintext RTSP egress (rtsp://)
# rtmps_bind = "0.0.0.0:1936"  # optional TLS RTMP ingest (rtmps://); no plaintext here
# rtsps_bind = "0.0.0.0:8322"  # optional TLS RTSP egress (rtsps://); no plaintext here
# hls_dir = "{}"
# public_base_url = "https://screen-spy.example.lan"
# public_rtsp_url = "rtsp://screen-spy.example.lan:8554"
# public_rtmp_url = "rtmp://screen-spy.example.lan:1935"
# public_rtmps_url = "rtmps://screen-spy.example.lan:1936"
# playback_token_ttl_secs = 0  # RTSP playback token lifetime (0 = never expires)
# webrtc_enabled = false       # WHEP (WebRTC) live playback; needs the `webrtc` build feature
# webrtc_bind_ip = "192.168.1.10"  # viewer-reachable UDP bind address; never 0.0.0.0/[::]
"#,
            default_hls_dir().display()
        )
    }
}

fn parse_bind(value: &str, field: &str) -> Result<SocketAddr> {
    value
        .parse()
        .with_context(|| format!("invalid {field} {value:?} (expected host:port)"))
}

/// The TLS binds may only be set when the server handed the plane a rustls
/// `ServerConfig` (built from `[tls].cert`/`[tls].key`). A TLS bind without key
/// material is a config error, not a silent plaintext downgrade.
pub fn validate_tls_binds(config: &MediaConfig, has_server_config: bool) -> Result<()> {
    if (config.rtmps_bind.is_some() || config.rtsps_bind.is_some()) && !has_server_config {
        anyhow::bail!(
            "[media] rtmps_bind/rtsps_bind require [tls].cert and [tls].key \
             (the media plane reuses them; no client certificate is required)"
        );
    }
    Ok(())
}

/// Resolve the configured `webrtc_bind_ip` for a started plane.
///
/// Without the `webrtc` cargo feature, enabling WHEP is a startup error: the
/// build cannot serve a stream it has no DTLS-SRTP transport for.
#[cfg(not(feature = "webrtc"))]
pub fn webrtc_bind_ip(config: &MediaConfig) -> Result<IpAddr> {
    let _ = config;
    anyhow::bail!(
        "[media] webrtc_enabled = true requires a build with the `webrtc` cargo \
         feature; rebuild with --features screen-spy-server/webrtc"
    )
}

/// Resolve the configured `webrtc_bind_ip` for a started plane.
///
/// The address must parse as an IPv4/IPv6 literal and must not be unspecified:
/// `0.0.0.0`/`[::]` cannot be advertised as an ICE candidate to a viewer.
#[cfg(feature = "webrtc")]
pub fn webrtc_bind_ip(config: &MediaConfig) -> Result<IpAddr> {
    let Some(value) = config
        .webrtc_bind_ip
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        anyhow::bail!(
            "[media] webrtc_enabled = true requires webrtc_bind_ip (a viewer-reachable \
             IPv4/IPv6 address)"
        );
    };
    let ip: IpAddr = value.parse().with_context(|| {
        format!("invalid [media] webrtc_bind_ip {value:?} (expected an IPv4 or IPv6 address)")
    })?;
    if ip.is_unspecified() {
        anyhow::bail!(
            "[media] webrtc_bind_ip must be a viewer-reachable address, not {ip} \
             (0.0.0.0/[::] cannot be advertised to viewers)"
        );
    }
    Ok(ip)
}

/// Hard cap on concurrent WHEP sessions. Each session owns one UDP socket and
/// one str0m driver; the cap bounds resource use from token-holding viewers.
#[cfg(feature = "webrtc")]
pub const MAX_WHEP_SESSIONS: usize = 32;

/// Session identifier shape: lowercase hexadecimal of a monotonic counter.
#[cfg(feature = "webrtc")]
fn whep_session_id(counter: u64) -> String {
    format!("{counter:x}")
}

/// Whether the active WHEP session count has reached [`MAX_WHEP_SESSIONS`].
#[cfg(feature = "webrtc")]
fn whep_session_cap_reached(active: usize) -> bool {
    active >= MAX_WHEP_SESSIONS
}

/// Errors from the WHEP media-plane methods, mapped to HTTP statuses by the
/// control server.
#[cfg(feature = "webrtc")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WhepError {
    /// WHEP is not enabled on this plane.
    Disabled,
    /// The active session cap was reached.
    SessionLimit,
    /// The egress gate rejected the presented token.
    Unauthorized,
    /// The SDP offer was empty, non-UTF-8, or unparseable.
    BadOffer(String),
    /// No session with the presented id exists.
    UnknownSession,
    /// A trickled ICE candidate was rejected by the transport.
    BadCandidate(String),
    /// Any other transport/signaling failure.
    Other(String),
}

#[cfg(feature = "webrtc")]
impl std::fmt::Display for WhepError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disabled => write!(f, "WHEP is not enabled"),
            Self::SessionLimit => write!(f, "too many active WHEP sessions"),
            Self::Unauthorized => write!(f, "WHEP egress denied"),
            Self::BadOffer(detail) => write!(f, "bad SDP offer: {detail}"),
            Self::UnknownSession => write!(f, "no such WHEP session"),
            Self::BadCandidate(detail) => write!(f, "bad ICE candidate: {detail}"),
            Self::Other(detail) => write!(f, "{detail}"),
        }
    }
}

#[cfg(feature = "webrtc")]
impl std::error::Error for WhepError {}

/// One live WHEP session: the transport (dropped to stop str0m) and the pump
/// task that streams media to the viewer.
#[cfg(feature = "webrtc")]
struct WhepSession {
    transport: Arc<dyn DtlsSrtpTransport>,
    pump: JoinHandle<()>,
}

/// WHEP state attached to an enabled plane.
#[cfg(feature = "webrtc")]
struct WhepState {
    endpoint: WhepEndpoint,
    /// Shared with each pump task so a finished session removes itself.
    sessions: Arc<tokio::sync::Mutex<HashMap<String, WhepSession>>>,
    bind_ip: IpAddr,
    next_session: AtomicU64,
}

/// Spawn one RTSP egress/ingest server task under the plane's shared shutdown
/// token. A listener fault marks the plane failed and cancels the token so the
/// server shuts down instead of silently losing the listener.
fn spawn_rtsp_server(
    mut rtsp: RtspServer,
    label: &'static str,
    publish_secret: &str,
    shutdown: &CancellationToken,
    failed: &Arc<AtomicBool>,
) -> JoinHandle<()> {
    if !publish_secret.is_empty() {
        rtsp = rtsp.with_gate(egress_gate(publish_secret));
    }
    let token = shutdown.clone();
    let failed = failed.clone();
    tokio::spawn(async move {
        match rtsp.run(token.clone()).await {
            Ok(()) => info!("{label} stopped"),
            Err(err) => {
                error!(error = %err, "{label} failed");
                failed.store(true, Ordering::SeqCst);
                token.cancel();
            }
        }
    })
}

/// A started live media plane.
///
/// `start` returns only after the engine and listeners are spawned; listener
/// faults surface as [`MediaPlane::failed`] and cancel the shared shutdown
/// token, so the caller can treat them as fatal.
pub struct MediaPlane {
    config: MediaConfig,
    hls_dir: PathBuf,
    failed: Arc<AtomicBool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// WHEP egress state, present only when `[media].webrtc_enabled = true`.
    #[cfg(feature = "webrtc")]
    whep: Option<WhepState>,
}

impl MediaPlane {
    /// Build the engine, start RTMP ingest, RTSP egress/ingest, and the HLS
    /// supervisor under `shutdown`. `publish_secret` gates RTMP/RTSP publishes
    /// with arcly's `TokenAuthenticator`; pass the server shared token.
    pub fn start(
        config: MediaConfig,
        publish_secret: &str,
        shutdown: CancellationToken,
        tls: Option<Arc<rustls::ServerConfig>>,
    ) -> Result<Arc<Self>> {
        let rtmp_bind = parse_bind(&config.rtmp_bind, "rtmp_bind")?;
        let rtsp_bind = parse_bind(&config.rtsp_bind, "rtsp_bind")?;
        let rtmps_bind = config
            .rtmps_bind
            .as_deref()
            .map(|value| parse_bind(value, "rtmps_bind"))
            .transpose()?;
        let rtsps_bind = config
            .rtsps_bind
            .as_deref()
            .map(|value| parse_bind(value, "rtsps_bind"))
            .transpose()?;
        validate_tls_binds(&config, tls.is_some())?;
        let hls_dir = config.hls_dir.clone();
        std::fs::create_dir_all(&hls_dir)
            .with_context(|| format!("creating HLS directory {}", hls_dir.display()))?;
        screen_spy_common::set_private_dir(&hls_dir)
            .with_context(|| format!("securing HLS directory {}", hls_dir.display()))?;

        let mut builder = Engine::builder().application(
            AppSpec::new(APP_NAME)
                .gop_cache(120)
                .broadcast_capacity(4096),
        );
        if !publish_secret.is_empty() {
            builder = builder.authenticator(TokenAuthenticator::new(publish_secret));
        }
        builder = builder.protocol(RtmpHandler::new(rtmp_bind));
        if let (Some(bind), Some(tls)) = (rtmps_bind, tls.clone()) {
            builder = builder.protocol(RtmpHandler::new(bind).with_tls(tls));
        }
        let engine = builder.build();

        // WHEP is opt-in and requires the cargo feature. Validate before any
        // listener is spawned so a misconfiguration is a clean startup error.
        #[cfg(not(feature = "webrtc"))]
        if config.webrtc_enabled {
            webrtc_bind_ip(&config)?;
            anyhow::bail!("[media] webrtc_enabled = true requires the `webrtc` cargo feature");
        }
        #[cfg(feature = "webrtc")]
        let whep = if config.webrtc_enabled {
            let bind_ip = webrtc_bind_ip(&config)?;
            let playback: Arc<dyn PlaybackRegistry> = engine.clone();
            let endpoint = WhepEndpoint::new(playback).with_gate(egress_gate(publish_secret));
            Some(WhepState {
                endpoint,
                sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
                bind_ip,
                next_session: AtomicU64::new(1),
            })
        } else {
            None
        };

        let failed = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::new();

        // RTMP ingest (engine drivers). A bind/listener fault is fatal: log it,
        // mark the plane failed, and cancel the shared token so the server
        // shuts down instead of silently losing media.
        {
            let engine = engine.clone();
            let token = shutdown.clone();
            let failed = failed.clone();
            tasks.push(tokio::spawn(async move {
                match engine.serve_registered(token.clone()).await {
                    Ok(()) => info!("rtmp/rtmps ingest stopped"),
                    Err(err) => {
                        error!(error = %err, "rtmp/rtmps ingest failed");
                        failed.store(true, Ordering::SeqCst);
                        token.cancel();
                    }
                }
            }));
        }

        // RTSP egress plus ANNOUNCE ingest, under the same token. Playback is
        // gated with the server shared token; when the token is empty the gate
        // is omitted, matching the publish authenticator's permit-all default.
        {
            tasks.push(spawn_rtsp_server(
                RtspServer::new(
                    engine.clone(),
                    IngestContext::new(engine.clone()),
                    rtsp_bind,
                ),
                "rtsp server",
                publish_secret,
                &shutdown,
                &failed,
            ));
            if let (Some(bind), Some(tls)) = (rtsps_bind, tls) {
                tasks.push(spawn_rtsp_server(
                    RtspServer::new(engine.clone(), IngestContext::new(engine.clone()), bind)
                        .with_tls(tls),
                    "rtsps server",
                    publish_secret,
                    &shutdown,
                    &failed,
                ));
            }
        }

        // One HLS packager per live stream.
        {
            let engine = engine.clone();
            let token = shutdown.clone();
            let dir = hls_dir.clone();
            tasks.push(tokio::spawn(
                async move { supervise(engine, token, dir).await },
            ));
        }

        info!(
            rtmp = %rtmp_bind,
            rtsp = %rtsp_bind,
            rtmps = ?rtmps_bind,
            rtsps = ?rtsps_bind,
            hls = %hls_dir.display(),
            "live media plane started"
        );

        Ok(Arc::new(Self {
            config,
            hls_dir,
            failed,
            tasks: Mutex::new(tasks),
            #[cfg(feature = "webrtc")]
            whep,
        }))
    }

    /// Root directory the HLS packagers write under (`<hls_dir>/live/<agent>`).
    pub fn hls_dir(&self) -> &Path {
        &self.hls_dir
    }

    /// Whether a listener or protocol task has failed since startup.
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::SeqCst)
    }

    /// The configured RTMP publish URL for one agent (token included).
    pub fn publish_url(
        &self,
        secret: &str,
        agent_id: &str,
        fallback_host: Option<&str>,
        now_ms: u64,
    ) -> Result<String> {
        publish_url(&self.config, secret, agent_id, fallback_host, now_ms)
    }

    /// Media URLs and audio capabilities for one agent. Every URL embeds a
    /// signed, agent-scoped playback token (never the master `token`): the RTSP
    /// URL as Basic userinfo, the HLS URL in its path, and the snapshot URL as
    /// `?token=` — media elements cannot send an auth header.
    pub fn media_info(
        &self,
        token: &str,
        agent_id: &str,
        fallback_host: Option<&str>,
        now_secs: u64,
    ) -> MediaInfo {
        MediaInfo::new(&self.config, token, agent_id, fallback_host, now_secs)
    }

    /// Whether WHEP playback is enabled on this plane.
    #[cfg(feature = "webrtc")]
    pub fn webrtc_enabled(&self) -> bool {
        self.whep.is_some()
    }

    /// Handle a WHEP `POST`: gate the request, negotiate via a fresh str0m
    /// transport, start the pump, and return `(session_id, answer_sdp)`.
    ///
    /// `token` is the agent-scoped playback token validated at the HTTP layer;
    /// it is also presented to arcly's [`EgressGate`] so the media plane itself
    /// refuses a stream it was not authorized to serve. The caller must reject
    /// an empty answer (the companion reports bind/negotiation failure as an
    /// empty SDP string, not an error).
    #[cfg(feature = "webrtc")]
    pub async fn whep_offer(
        &self,
        agent: &str,
        token: &str,
        offer: &str,
        peer: Option<SocketAddr>,
    ) -> Result<(String, String), WhepError> {
        let whep = self.whep.as_ref().ok_or(WhepError::Disabled)?;

        // Fail fast at the cap; re-check atomically at insert below.
        if whep_session_cap_reached(whep.sessions.lock().await.len()) {
            return Err(WhepError::SessionLimit);
        }

        let transport: Arc<dyn DtlsSrtpTransport> = Arc::new(Str0mTransport::new(whep.bind_ip));
        let (resource, answer) = whep
            .endpoint
            .accept_offer_gated(
                offer,
                stream_key(agent),
                Some(token.to_string()),
                peer,
                transport.clone(),
            )
            .await
            .map_err(|err| match err {
                StreamError::Unauthorized(_) => WhepError::Unauthorized,
                StreamError::Protocol { detail, .. } => WhepError::BadOffer(detail),
                other => WhepError::Other(other.to_string()),
            })?;

        // The companion signals a bind/negotiation failure with an empty
        // answer while returning `Ok`; turn that into a 400 at the route.
        if answer.is_empty() {
            return Err(WhepError::BadOffer(
                "transport produced no SDP answer (offer rejected or UDP bind failed)".into(),
            ));
        }

        let session_id = whep_session_id(whep.next_session.fetch_add(1, Ordering::Relaxed));
        let sessions = whep.sessions.clone();
        let cleanup_id = session_id.clone();
        // The pump removes its own map entry when it ends. If it finished
        // before the insert below (an offline stream), the insert sees a
        // finished task and removes it immediately.
        let pump = tokio::spawn(async move {
            if let Err(err) = resource.pump().await {
                warn!(session = %cleanup_id, error = %err, "WHEP egress pump ended with error");
            }
            sessions.lock().await.remove(&cleanup_id);
        });

        let mut sessions = whep.sessions.lock().await;
        if whep_session_cap_reached(sessions.len()) {
            pump.abort();
            return Err(WhepError::SessionLimit);
        }
        sessions.insert(session_id.clone(), WhepSession { transport, pump });
        if sessions
            .get(&session_id)
            .map(|session| session.pump.is_finished())
            .unwrap_or(false)
        {
            sessions.remove(&session_id);
        }
        Ok((session_id, answer))
    }

    /// Apply a trickle-ICE `PATCH` fragment to an existing session. End-of-
    /// candidates entries are ignored (the companion transport no-ops on them),
    /// and each candidate is handed to the transport without the `candidate:`
    /// prefix, which it re-adds.
    #[cfg(feature = "webrtc")]
    pub async fn whep_trickle(&self, session: &str, fragment: &str) -> Result<usize, WhepError> {
        let whep = self.whep.as_ref().ok_or(WhepError::Disabled)?;
        let transport = {
            let sessions = whep.sessions.lock().await;
            sessions
                .get(session)
                .map(|session| session.transport.clone())
        }
        .ok_or(WhepError::UnknownSession)?;

        let mut added = 0usize;
        for candidate in parse_trickle(fragment) {
            if candidate.is_end_of_candidates() {
                continue;
            }
            transport
                .add_remote_candidate(&candidate.candidate)
                .await
                .map_err(|err| WhepError::BadCandidate(err.to_string()))?;
            added += 1;
        }
        Ok(added)
    }

    /// Tear down one WHEP session: remove it, abort the pump, and drop the
    /// transport (whose `Drop` cancels the str0m driver). Returns whether the
    /// session existed.
    #[cfg(feature = "webrtc")]
    pub async fn whep_close(&self, session: &str) -> bool {
        let Some(whep) = self.whep.as_ref() else {
            return false;
        };
        let removed = whep.sessions.lock().await.remove(session);
        match removed {
            Some(session) => {
                session.pump.abort();
                drop(session.transport);
                true
            }
            None => false,
        }
    }

    /// Await the protocol tasks after `shutdown` is cancelled. Bounded so a
    /// wedged task cannot hang process exit.
    pub async fn join(&self) {
        // Drop every WHEP session first so its pump and str0m driver stop
        // before the engine goes away.
        #[cfg(feature = "webrtc")]
        if let Some(whep) = self.whep.as_ref() {
            let mut sessions = whep.sessions.lock().await;
            for (_, session) in sessions.drain() {
                session.pump.abort();
                drop(session.transport);
            }
        }
        let tasks = {
            let mut guard = self
                .tasks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *guard)
        };
        for task in tasks {
            match tokio::time::timeout(TASK_JOIN_TIMEOUT, task).await {
                Ok(Ok(())) => {}
                Ok(Err(err)) => warn!(error = %err, "media task failed"),
                Err(_) => warn!("media task did not stop promptly"),
            }
        }
    }
}

/// Poll the engine's live registry and keep exactly one HLS packager per stream.
async fn supervise(engine: Arc<Engine>, shutdown: CancellationToken, hls_dir: PathBuf) {
    let mut supervisor = Supervisor::new(APP_NAME);
    let mut tasks: std::collections::HashMap<arcly_stream::StreamId, JoinHandle<()>> =
        std::collections::HashMap::new();
    let mut tick = tokio::time::interval(SUPERVISOR_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tick.tick() => {
                // Tasks whose publisher went away (package_to returns when the
                // stream bus closes) are removed so a reconnect can respawn.
                let finished: Vec<_> = tasks
                    .iter()
                    .filter(|(_, task)| task.is_finished())
                    .map(|(id, _)| id.clone())
                    .collect();
                for id in &finished {
                    tasks.remove(id);
                }

                let live = engine.list_streams(supervisor.app()).unwrap_or_default();
                for id in supervisor.reconcile(&live, &finished) {
                    let key = supervisor.key_for(&id);
                    let Ok(handle) = engine.get_stream(&key) else {
                        // Publish ended between list_streams and get_stream.
                        supervisor.mark_finished(&id);
                        continue;
                    };
                    let dir = hls_dir.clone();
                    let token = shutdown.clone();
                    let stream_id = id.clone();
                    let prefix = hls_prefix(stream_id.as_str());
                    // Seed the new packager past whatever a previous publish
                    // (or process) already wrote for this agent: segment URIs and
                    // the playlist sequence must keep moving forward.
                    let start_seq = scan_next_segment_seq(&hls_dir.join(&prefix)).unwrap_or(0);
                    let task = tokio::spawn(async move {
                        let mut packager = HlsSegmenter::with_start_seq(
                            MpegTsMuxer::new(),
                            FsStorage::new(dir),
                            prefix,
                            HLS_TARGET_SECS,
                            HLS_WINDOW,
                            start_seq,
                        );
                        info!(stream = %stream_id, start_seq, "hls packager started");
                        match handle.package_to(&token, &mut packager).await {
                            Ok(()) => info!(stream = %stream_id, "hls packager stopped"),
                            Err(err) => warn!(
                                stream = %stream_id,
                                error = %err,
                                "hls packager failed"
                            ),
                        }
                    });
                    tasks.insert(id, task);
                }
            }
        }
    }

    // Shutdown: the token is cancelled, so package_to flushes the final segment
    // and writes #EXT-X-ENDLIST. Bound each wait so one wedged task cannot hang.
    for (_, task) in tasks {
        let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
    }
}

// ------------------------------------------------------------------ pure helpers

/// Whether `id` is safe to use as one HLS path component.
///
/// The control server advertises `[A-Za-z0-9._-]{1,64}`; leading dots (and
/// `.`/`..`) are additionally rejected so an ID can never traverse upward.
pub fn valid_media_agent_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !id.starts_with('.')
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

/// Whether `file` is one of the packager's published filenames.
pub fn valid_hls_file(file: &str) -> bool {
    if matches!(file, "master.m3u8" | "index.m3u8") {
        return true;
    }
    let Some(number) = file.strip_prefix("seg").and_then(|s| s.strip_suffix(".ts")) else {
        return false;
    };
    !number.is_empty() && number.len() <= 20 && number.bytes().all(|b| b.is_ascii_digit())
}

/// Upper bound on a segment number accepted from an output directory.
///
/// A stray or malicious `segN.ts` with an absurd `N` must not inflate the next
/// sequence into overflow territory. At the 2 s target this cap is ~63 years of
/// uninterrupted output, so a real stream can never reach it; names above it are
/// treated as junk and ignored.
pub(crate) const MAX_SCANNED_SEGMENT_SEQ: u64 = 1_000_000_000;

/// Next segment sequence for a stream directory: `max(segN.ts) + 1`.
///
/// Returns `None` when `dir` is missing, empty, or contains no parsable segment
/// name; callers start at 0 in that case. Only names of the exact form
/// `seg<digits>.ts` count — playlists, `init.*`, part files, and any other junk
/// are ignored. `N` larger than [`MAX_SCANNED_SEGMENT_SEQ`] is ignored too.
///
/// Scanning the directory (rather than an in-memory counter) is deliberate: it
/// makes segment numbering survive both a publisher reconnect and a process
/// restart, when no state from the previous run is in memory.
pub(crate) fn scan_next_segment_seq(dir: &Path) -> Option<u64> {
    let mut max: Option<u64> = None;
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(number) = name.strip_prefix("seg").and_then(|s| s.strip_suffix(".ts")) else {
            continue;
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let Ok(number) = number.parse::<u64>() else {
            continue;
        };
        if number > MAX_SCANNED_SEGMENT_SEQ {
            continue;
        }
        max = Some(max.map_or(number, |current| current.max(number)));
    }
    max.and_then(|number| number.checked_add(1))
}

/// Resolve an HLS file under `<hls_dir>/live/<agent_id>/`, or `None` when the
/// agent id or filename fails validation.
pub fn hls_file_path(hls_dir: &Path, agent_id: &str, file: &str) -> Option<PathBuf> {
    if !valid_media_agent_id(agent_id) || !valid_hls_file(file) {
        return None;
    }
    Some(hls_dir.join(APP_NAME).join(agent_id).join(file))
}

/// Engine prefix the packager writes under (`live/<agent_id>`).
pub fn hls_prefix(agent_id: &str) -> String {
    format!("{APP_NAME}/{agent_id}")
}

/// Engine key for an agent's live stream.
pub fn stream_key(agent_id: &str) -> StreamKey {
    StreamKey::new(APP_NAME, agent_id)
}

/// Mint an arcly publish token for `<APP_NAME>/<agent_id>`.
///
/// Phase 9b agents append it to the RTMP stream name (`?token=...`) or RTSP URI.
pub fn mint_publish_token(secret: &str, agent_id: &str, expires_at: u64) -> String {
    TokenAuthenticator::new(secret).sign(&stream_key(agent_id), expires_at)
}

/// Sentinel expiry for a non-expiring signed token. arcly's
/// [`TokenAuthenticator`] treats `now > expiry` as expired, so `0` would already
/// be expired; `u64::MAX` can never be reached by the wall clock and is the
/// correct "never".
pub const NON_EXPIRING_EXPIRY: u64 = u64::MAX;

/// App name the playback tokens are signed under.
///
/// The signed message arcly's [`TokenAuthenticator`] covers is
/// `"app/stream:expiry"`, with no notion of direction. Signing a playback token
/// over the publish key (`live/<agent>`) would therefore make every viewer URL a
/// valid **publish** credential for that agent, letting whoever holds a playback
/// URL inject video into a child's live stream. Playback tokens are signed over
/// this separate app instead, so the two credentials cannot stand in for each
/// other; the publish path only ever verifies `live/<agent>`.
pub const PLAYBACK_TOKEN_APP: &str = "screen-spy-play";

/// The key a playback token is signed over: [`PLAYBACK_TOKEN_APP`]/`<agent>`.
fn playback_signing_key(agent_id: &str) -> StreamKey {
    StreamKey::new(PLAYBACK_TOKEN_APP, agent_id)
}

/// Mint an agent-scoped RTSP playback token in the existing signed-token format
/// (`<expiry>:<hex-sig>`, signed over [`playback_signing_key`]). `ttl_secs == 0`
/// mints a non-expiring token; otherwise the token is valid for `ttl_secs`
/// seconds from `now_secs`.
pub fn mint_playback_token(secret: &str, agent_id: &str, ttl_secs: u64, now_secs: u64) -> String {
    let expires_at = if ttl_secs == 0 {
        NON_EXPIRING_EXPIRY
    } else {
        now_secs.saturating_add(ttl_secs)
    };
    TokenAuthenticator::new(secret).sign(&playback_signing_key(agent_id), expires_at)
}

/// Verify a presented credential as the agent's scoped playback token.
///
/// This is the gate the HLS and snapshot routes use: only a token minted with
/// [`mint_playback_token`] for exactly this agent verifies. The master token,
/// a publish token (signed over `live/<agent>`), another agent's playback
/// token, and an empty token all fail.
pub fn verify_playback_token(secret: &str, agent_id: &str, presented: &str) -> bool {
    TokenAuthenticator::new(secret)
        .verify(&playback_signing_key(agent_id), presented)
        .is_ok()
}

/// Reject a playback-token TTL that would overflow the signed token's Unix-time
/// expiry field when added to the current wall clock. `0` (never expires) is
/// always valid.
pub fn validate_playback_token_ttl(ttl_secs: u64) -> Result<()> {
    if ttl_secs != 0 && now_unix_secs().checked_add(ttl_secs).is_none() {
        anyhow::bail!(
            "[media] playback_token_ttl_secs is too large: adding it to the current \
             Unix time overflows the token expiry field"
        );
    }
    Ok(())
}

/// Seconds since the Unix epoch, saturating to 0 before 1970.
fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Build the RTSP egress gate.
///
/// Playback is allowed only when the requested stream is under [`APP_NAME`]
/// with a valid agent id AND the presented credential is one of:
///
/// 1. the server's shared token (constant-time, the admin/back-compat path), or
/// 2. a signed token minted with [`mint_playback_token`] for exactly that
///    agent, under the playback signing domain ([`PLAYBACK_TOKEN_APP`]).
///
/// The raw shared token is the master credential; the signed token is the
/// scoped form embedded in every playback URL the server returns, so it cannot
/// unlock a different agent — and, because it is signed over a different key
/// than a publish token, it cannot be replayed as a publish credential either.
pub fn egress_gate(server_token: &str) -> EgressGate {
    let secret = server_token.to_string();
    Arc::new(move |key, presented, _peer| {
        let secret = secret.clone();
        Box::pin(async move {
            if key.app.as_str() != APP_NAME || !valid_media_agent_id(key.stream_id.as_str()) {
                return false;
            }
            let Some(presented) = presented else {
                return false;
            };
            if screen_spy_common::token_matches(&secret, Some(&presented)) {
                return true;
            }
            TokenAuthenticator::new(secret.as_str())
                .verify(&playback_signing_key(key.stream_id.as_str()), &presented)
                .is_ok()
        })
    })
}

/// Relative HLS route path the control server mounts.
pub fn hls_route(agent_id: &str, token: &str, file: &str) -> String {
    format!("{HLS_ROUTE_PREFIX}/{agent_id}/{token}/{file}")
}

/// Join a public origin with an absolute path, trimming one slash at the seam.
pub fn join_url(base: &str, path: &str) -> String {
    format!(
        "{}/{}",
        base.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

/// HLS URL: absolute when `base` is set, otherwise the relative route path.
pub fn hls_url(base: Option<&str>, agent_id: &str, token: &str, file: &str) -> String {
    let path = hls_route(agent_id, token, file);
    match base.map(str::trim).filter(|base| !base.is_empty()) {
        Some(base) => join_url(base, &path),
        None => path,
    }
}

/// Relative snapshot route path with an agent-scoped playback token in the
/// query. Media players cannot send an `Authorization` header, so the snapshot
/// URL carries the token the same way the HLS URL carries it in its path.
pub fn snapshot_route(agent_id: &str, token: &str) -> String {
    format!("/api/agents/{agent_id}/snapshot?token={token}")
}

/// Snapshot URL: absolute when `base` is set, otherwise the relative route
/// path. The `?token=` value is the agent-scoped playback token, never the
/// master token.
pub fn snapshot_url(base: Option<&str>, agent_id: &str, token: &str) -> String {
    let path = snapshot_route(agent_id, token);
    match base.map(str::trim).filter(|base| !base.is_empty()) {
        Some(base) => join_url(base, &path),
        None => path,
    }
}

/// Relative WHEP route path: `POST` here with an SDP offer, then `PATCH`/`DELETE`
/// the returned `Location`. The token is the agent-scoped playback token in the
/// path (a browser `fetch` cannot send an Authorization header for WebRTC).
pub fn whep_route(agent_id: &str, token: &str) -> String {
    format!("/media/whep/{agent_id}/{token}")
}

/// WHEP URL: absolute when `base` is set, otherwise the relative route path.
pub fn whep_url(base: Option<&str>, agent_id: &str, token: &str) -> String {
    let path = whep_route(agent_id, token);
    match base.map(str::trim).filter(|base| !base.is_empty()) {
        Some(base) => join_url(base, &path),
        None => path,
    }
}

/// Strip a port (and IPv6 brackets) from a `Host`/authority value.
pub fn host_only(authority: &str) -> &str {
    let authority = authority.trim();
    if let Some(rest) = authority.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    authority.split(':').next().unwrap_or(authority)
}

/// RTSP URL for an agent's stream.
///
/// Uses `public_rtsp_url` when configured; otherwise derives one from
/// `rtsp_bind`. An unspecified bind host (`0.0.0.0`/`[::]`) falls back to the
/// request host, then `127.0.0.1`. The token is embedded as Basic-auth
/// userinfo (`agent_id:token`) so the URL is directly usable by ffmpeg and
/// Home Assistant; callers pass the agent-scoped signed playback token, never
/// the master token. Clients that cannot send Basic auth may instead append
/// `?token=<token>` (the documented fallback).
pub fn rtsp_url(
    public_rtsp_url: Option<&str>,
    rtsp_bind: &str,
    fallback_host: Option<&str>,
    agent_id: &str,
    token: &str,
) -> String {
    let path = format!("/{APP_NAME}/{agent_id}");
    let userinfo = format!("{agent_id}:{token}");
    if let Some(base) = public_rtsp_url
        .map(str::trim)
        .filter(|base| !base.is_empty())
    {
        return format!(
            "{}{path}",
            with_userinfo(base.trim_end_matches('/'), &userinfo)
        );
    }
    let (host, port) = match rtsp_bind.parse::<SocketAddr>() {
        Ok(addr) if addr.ip().is_unspecified() => {
            let host = fallback_host
                .map(host_only)
                .filter(|host| !host.is_empty())
                .unwrap_or("127.0.0.1");
            (host.to_string(), addr.port())
        }
        Ok(addr) => (addr.ip().to_string(), addr.port()),
        Err(_) => ("127.0.0.1".to_string(), 8554),
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    format!("rtsp://{userinfo}@{host}:{port}{path}")
}

/// Insert `userinfo@` after the scheme of a `rtsp://host[:port]` base URL,
/// replacing any credential it already carries.
fn with_userinfo(base: &str, userinfo: &str) -> String {
    match base.split_once("://") {
        Some((scheme, rest)) => {
            // Drop an existing `user:pass@` so a configured public URL that
            // already has credentials does not become `a:b@c:d@host`.
            let authority_end = rest.find('/').unwrap_or(rest.len());
            let (authority, path) = rest.split_at(authority_end);
            let host = authority
                .rsplit_once('@')
                .map_or(authority, |(_, host)| host);
            format!("{scheme}://{userinfo}@{host}{path}")
        }
        None => base.to_string(),
    }
}

/// Lifetime of a server-minted RTMP publish token.
pub const PUBLISH_TOKEN_TTL_SECS: u64 = 24 * 60 * 60;

/// Build the RTMP(S) publish URL an agent should push to.
///
/// When `rtmps_bind` is set the URL is `rtmps://` (RTMP over TLS, the encrypted
/// ingest path); otherwise it stays `rtmp://`. Prefers the matching
/// `public_rtmps_url`/`public_rtmp_url`; otherwise derives the scheme, host, and
/// port from `rtmps_bind`/`rtmp_bind`, using the request `Host` when the bind
/// address is unspecified (`0.0.0.0`/`[::]`). The token is minted with
/// [`mint_publish_token`] and expires after [`PUBLISH_TOKEN_TTL_SECS`]. Returns
/// an error when no usable address can be derived; the error never contains the
/// token.
pub fn publish_url(
    config: &MediaConfig,
    secret: &str,
    agent_id: &str,
    fallback_host: Option<&str>,
    now_ms: u64,
) -> Result<String> {
    if !valid_media_agent_id(agent_id) {
        return Err(anyhow::anyhow!("invalid media agent id"));
    }
    let expires_at = now_ms / 1000 + PUBLISH_TOKEN_TTL_SECS;
    let token = mint_publish_token(secret, agent_id, expires_at);
    let path = format!("/{APP_NAME}/{agent_id}?token={token}");

    let (scheme, public_url, bind, bind_field) = if config.rtmps_bind.is_some() {
        (
            "rtmps",
            config.public_rtmps_url.as_deref(),
            config.rtmps_bind.as_deref().unwrap_or_default(),
            "rtmps_bind",
        )
    } else {
        (
            "rtmp",
            config.public_rtmp_url.as_deref(),
            config.rtmp_bind.as_str(),
            "rtmp_bind",
        )
    };

    if let Some(base) = public_url.map(str::trim).filter(|base| !base.is_empty()) {
        return Ok(join_url(base, &path));
    }

    let addr: SocketAddr = bind
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid {bind_field}; cannot derive a publish URL"))?;
    let host = if addr.ip().is_unspecified() {
        fallback_host
            .map(host_only)
            .filter(|host| !host.is_empty())
            .unwrap_or("127.0.0.1")
            .to_string()
    } else {
        addr.ip().to_string()
    };
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    Ok(format!("{scheme}://{host}:{}{path}", addr.port()))
}

/// Redact a publish URL's token for logging. Both the URL and its token are
/// secrets; everything after `token=` is discarded.
pub fn redact_publish_url(url: &str) -> String {
    match url.split_once("token=") {
        Some((head, _)) => format!("{head}token=REDACTED"),
        None => url.to_string(),
    }
}

pub fn hls_content_type(file: &str) -> &'static str {
    if file.ends_with(".m3u8") {
        "application/vnd.apple.mpegurl"
    } else {
        "video/mp2t"
    }
}

pub fn hls_cache_control(file: &str) -> &'static str {
    if file.ends_with(".m3u8") {
        "no-cache"
    } else {
        "public, max-age=5"
    }
}

// --------------------------------------------------------------------- media info

/// Audio capability flags. RTSP egress carries AAC via the vendored fork;
/// RTSP ingest still drops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaAudio {
    pub hls: bool,
    pub rtsp: bool,
}

/// JSON returned by `GET /api/agents/{agent_id}/media`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfo {
    pub agent_id: String,
    pub hls_url: String,
    pub rtsp_url: String,
    pub snapshot_url: String,
    /// WHEP signaling URL when `[media].webrtc_enabled` is set in a build with
    /// the `webrtc` feature. Absent (omitted from JSON) otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub whep_url: Option<String>,
    pub audio: MediaAudio,
}

impl MediaInfo {
    /// Build the media descriptor. Every viewer-facing URL embeds a signed,
    /// agent-scoped playback token minted with [`mint_playback_token`]: the HLS
    /// URL carries it in the path (browser media elements cannot send an
    /// Authorization header), the snapshot URL carries it as `?token=`, and the
    /// RTSP URL embeds it as Basic userinfo. The master token never appears in
    /// any of them, so a viewer that receives one URL cannot replay it against
    /// another agent's stream.
    pub fn new(
        config: &MediaConfig,
        token: &str,
        agent_id: &str,
        fallback_host: Option<&str>,
        now_secs: u64,
    ) -> Self {
        let base = config.public_base_url.as_deref();
        let playback =
            mint_playback_token(token, agent_id, config.playback_token_ttl_secs, now_secs);
        let whep_url = if config.webrtc_enabled && cfg!(feature = "webrtc") {
            Some(whep_url(base, agent_id, &playback))
        } else {
            None
        };
        Self {
            agent_id: agent_id.to_string(),
            hls_url: hls_url(base, agent_id, &playback, "index.m3u8"),
            rtsp_url: rtsp_url(
                config.public_rtsp_url.as_deref(),
                &config.rtsp_bind,
                fallback_host,
                agent_id,
                &playback,
            ),
            snapshot_url: snapshot_url(base, agent_id, &playback),
            whep_url,
            // HLS and RTSP both carry AAC from an RTMP publisher. RTSP ingest
            // still drops AAC; only egress is affected here.
            audio: MediaAudio {
                hls: true,
                rtsp: true,
            },
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
mod tests {
    use super::*;
    use arcly_stream::TokenAuthenticator;
    use std::sync::atomic::AtomicU64;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A unique scratch path under the OS temp dir. It is not created; callers
    /// create or omit it as the test requires and remove it when done.
    fn temp_dir(tag: &str) -> PathBuf {
        let n = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("screen-spy-media-{tag}-{}-{n}", std::process::id()))
    }

    fn config() -> MediaConfig {
        MediaConfig {
            enabled: true,
            rtmp_bind: "127.0.0.1:1935".into(),
            rtsp_bind: "127.0.0.1:8554".into(),
            rtmps_bind: None,
            rtsps_bind: None,
            hls_dir: PathBuf::from("/tmp/screen-spy-hls"),
            public_base_url: None,
            public_rtsp_url: None,
            public_rtmp_url: None,
            public_rtmps_url: None,
            playback_token_ttl_secs: 0,
            webrtc_enabled: false,
            webrtc_bind_ip: None,
        }
    }

    /// Extract the token (password) from an `rtsp://agent:token@host/...` URL,
    /// matching how the vendored RTSP egress parses Basic auth: it splits the
    /// userinfo at the first `:` and treats the remainder as the token.
    fn rtsp_userinfo_token(url: &str) -> Option<String> {
        let rest = url.split_once("://")?.1;
        let authority = rest.split('/').next()?;
        let userinfo = authority.rsplit_once('@')?.0;
        userinfo.split_once(':').map(|(_, token)| token.to_string())
    }

    /// Extract the token from an HLS URL path (`/media/hls/<agent>/<token>/<file>`).
    fn hls_token(url: &str) -> Option<String> {
        let rest = url.split("/media/hls/").nth(1)?;
        let mut parts = rest.splitn(3, '/');
        let _agent = parts.next()?;
        parts.next().map(str::to_string)
    }

    /// Extract the token from a WHEP URL (`/media/whep/<agent>/<token>`), which
    /// may be absolute (`http://base/...`).
    fn whep_token(url: &str) -> Option<String> {
        let rest = url.split("/media/whep/").nth(1)?;
        let mut parts = rest.splitn(2, '/');
        let _agent = parts.next()?;
        parts.next().map(str::to_string)
    }

    #[cfg_attr(test, test)]
    fn media_config_defaults_are_off_and_safe() {
        let cfg = MediaConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(cfg.rtmp_bind, DEFAULT_RTMP_BIND);
        assert_eq!(cfg.rtsp_bind, DEFAULT_RTSP_BIND);
        assert!(cfg.rtmps_bind.is_none());
        assert!(cfg.rtsps_bind.is_none());
        assert!(cfg.hls_dir.ends_with("screen-spy/hls"));
        assert!(cfg.public_base_url.is_none());
        assert!(cfg.public_rtsp_url.is_none());
        assert!(cfg.public_rtmp_url.is_none());
        assert!(cfg.public_rtmps_url.is_none());
        assert_eq!(cfg.playback_token_ttl_secs, 0);
        assert!(!cfg.webrtc_enabled);
        assert!(cfg.webrtc_bind_ip.is_none());
        let example = MediaConfig::example_toml();
        assert!(example.contains("# [media]"));
        assert!(example.contains("# enabled = false"));
        assert!(example.contains("rtmps_bind"));
        assert!(example.contains("rtsps_bind"));
        assert!(example.contains("public_rtmps_url"));
        assert!(example.contains("public_rtmp_url"));
        assert!(example.contains("playback_token_ttl_secs"));
        assert!(example.contains("webrtc_enabled"));
        assert!(example.contains("webrtc_bind_ip"));
    }

    #[cfg_attr(test, test)]
    fn media_config_parses_partial_table() {
        let cfg: MediaConfig = toml::from_str(
            r#"
enabled = true
rtmp_bind = "127.0.0.1:19350"
"#,
        )
        .unwrap();
        assert!(cfg.enabled);
        assert_eq!(cfg.rtmp_bind, "127.0.0.1:19350");
        assert_eq!(cfg.rtsp_bind, DEFAULT_RTSP_BIND);
        assert!(cfg.hls_dir.ends_with("screen-spy/hls"));
        assert_eq!(cfg.playback_token_ttl_secs, 0);
        assert!(!cfg.webrtc_enabled);
        assert!(cfg.webrtc_bind_ip.is_none());
    }

    /// `webrtc_enabled` without a reachable literal address must be a startup
    /// error. Without the cargo feature it always is, naming the feature.
    #[cfg_attr(test, test)]
    fn webrtc_config_requires_the_feature_and_a_reachable_bind_ip() {
        let mut cfg = config();
        cfg.webrtc_enabled = true;

        cfg.webrtc_bind_ip = None;
        assert!(webrtc_bind_ip(&cfg).is_err(), "missing bind ip must fail");

        cfg.webrtc_bind_ip = Some("0.0.0.0".into());
        assert!(webrtc_bind_ip(&cfg).is_err(), "unspecified IPv4 must fail");
        cfg.webrtc_bind_ip = Some("::".into());
        assert!(webrtc_bind_ip(&cfg).is_err(), "unspecified IPv6 must fail");

        cfg.webrtc_bind_ip = Some("not-an-address".into());
        assert!(webrtc_bind_ip(&cfg).is_err(), "garbage must fail");

        cfg.webrtc_bind_ip = Some("127.0.0.1".into());
        #[cfg(feature = "webrtc")]
        assert_eq!(webrtc_bind_ip(&cfg).unwrap(), IpAddr::from([127, 0, 0, 1]));
        #[cfg(not(feature = "webrtc"))]
        {
            let err = webrtc_bind_ip(&cfg).unwrap_err().to_string();
            assert!(
                err.contains("webrtc") && err.contains("feature"),
                "feature-off error must name the feature: {err}"
            );
        }

        cfg.webrtc_bind_ip = Some("::1".into());
        #[cfg(feature = "webrtc")]
        assert_eq!(
            webrtc_bind_ip(&cfg).unwrap(),
            IpAddr::from(std::net::Ipv6Addr::LOCALHOST)
        );
    }

    /// Session ids are lowercase hexadecimal and the cap trips at exactly 32.
    #[cfg(feature = "webrtc")]
    #[cfg_attr(test, test)]
    fn whep_session_ids_and_cap_are_bounded() {
        for n in [1u64, 15, 16, 255, 4096, u64::MAX] {
            let id = whep_session_id(n);
            assert!(!id.is_empty());
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                "session id {id:?} is not lowercase hex"
            );
        }
        assert_eq!(whep_session_id(1), "1");
        assert_eq!(whep_session_id(255), "ff");
        assert!(!whep_session_cap_reached(MAX_WHEP_SESSIONS - 1));
        assert!(whep_session_cap_reached(MAX_WHEP_SESSIONS));
        assert!(whep_session_cap_reached(MAX_WHEP_SESSIONS + 1));
    }

    #[cfg_attr(test, test)]
    fn agent_ids_are_one_safe_path_component() {
        for ok in ["cam", "kid-pc", "a.b_c-1", "0", &"a".repeat(64)] {
            assert!(valid_media_agent_id(ok), "should accept {ok:?}");
        }
        for bad in [
            "",
            "a/b",
            "a\\b",
            "..",
            ".",
            ".hidden",
            "cam cam",
            "cam\x00",
            &"a".repeat(65),
        ] {
            assert!(!valid_media_agent_id(bad), "should reject {bad:?}");
        }
    }

    #[cfg_attr(test, test)]
    fn hls_filenames_are_strict() {
        for ok in ["master.m3u8", "index.m3u8", "seg0.ts", "seg123.ts"] {
            assert!(valid_hls_file(ok), "should accept {ok:?}");
        }
        for bad in [
            "",
            "..",
            "../index.m3u8",
            "seg.ts",
            "seg-1.ts",
            "seg0.m4s",
            "index.m3u8/..",
            "init.mp4",
            "master.mp4",
        ] {
            assert!(!valid_hls_file(bad), "should reject {bad:?}");
        }
    }

    #[cfg_attr(test, test)]
    fn hls_paths_stay_under_the_stream_directory() {
        let root = Path::new("/srv/hls");
        assert_eq!(
            hls_file_path(root, "cam", "index.m3u8"),
            Some(PathBuf::from("/srv/hls/live/cam/index.m3u8"))
        );
        assert_eq!(hls_file_path(root, "..", "index.m3u8"), None);
        assert_eq!(hls_file_path(root, "cam", "../secret"), None);
        assert_eq!(
            hls_file_path(root, "cam", "seg1.ts"),
            Some(PathBuf::from("/srv/hls/live/cam/seg1.ts"))
        );
    }

    #[cfg_attr(test, test)]
    fn scan_next_segment_seq_is_none_for_missing_and_empty_dirs() {
        // A missing directory (fresh install, agent never published).
        let missing = temp_dir("scan-missing");
        let _ = std::fs::remove_dir_all(&missing);
        assert_eq!(scan_next_segment_seq(&missing), None);

        // An existing but empty directory.
        let empty = temp_dir("scan-empty");
        std::fs::create_dir_all(&empty).unwrap();
        assert_eq!(scan_next_segment_seq(&empty), None);
        // supervise() maps "no segments" to a zero start.
        assert_eq!(scan_next_segment_seq(&empty).unwrap_or(0), 0);

        let _ = std::fs::remove_dir_all(&empty);
    }

    #[cfg_attr(test, test)]
    fn scan_next_segment_seq_returns_highest_plus_one_across_gaps() {
        let dir = temp_dir("scan-gaps");
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["seg0.ts", "seg2.ts", "seg11.ts"] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        assert_eq!(scan_next_segment_seq(&dir), Some(12));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(test, test)]
    fn scan_next_segment_seq_ignores_junk_names() {
        let dir = temp_dir("scan-junk");
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "index.m3u8",
            "master.m3u8",
            "init.mp4",
            "seg.ts",
            "seg-1.ts",
            "seg3.m4s",
            "seg4.ts.bak",
            "seg0.1.ts",
            "SEG5.ts",
            "seg 6.ts",
        ] {
            std::fs::write(dir.join(name), b"x").unwrap();
        }
        std::fs::write(dir.join("seg7.ts"), b"x").unwrap();
        assert_eq!(
            scan_next_segment_seq(&dir),
            Some(8),
            "only the well-formed seg7.ts counts"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(test, test)]
    fn scan_next_segment_seq_caps_absurd_numbers() {
        let dir = temp_dir("scan-cap");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("seg7.ts"), b"x").unwrap();
        // One past the cap, and a name too long to parse as u64, are ignored.
        std::fs::write(
            dir.join(format!("seg{}.ts", MAX_SCANNED_SEGMENT_SEQ + 1)),
            b"x",
        )
        .unwrap();
        std::fs::write(dir.join("seg99999999999999999999.ts"), b"x").unwrap();
        assert_eq!(
            scan_next_segment_seq(&dir),
            Some(8),
            "absurd names must not inflate the counter"
        );

        // Exactly at the cap is accepted, and +1 does not overflow.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("seg{MAX_SCANNED_SEGMENT_SEQ}.ts")), b"x").unwrap();
        assert_eq!(
            scan_next_segment_seq(&dir),
            Some(MAX_SCANNED_SEGMENT_SEQ + 1)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg_attr(test, test)]
    fn hls_urls_are_relative_without_a_public_origin() {
        assert_eq!(
            hls_url(None, "cam", "tok", "index.m3u8"),
            "/media/hls/cam/tok/index.m3u8"
        );
        assert_eq!(
            hls_url(Some("https://spy.example/"), "cam", "tok", "seg0.ts"),
            "https://spy.example/media/hls/cam/tok/seg0.ts"
        );
        assert_eq!(
            hls_url(Some("   "), "cam", "tok", "master.m3u8"),
            "/media/hls/cam/tok/master.m3u8"
        );
    }

    #[cfg_attr(test, test)]
    fn rtsp_urls_use_public_origin_or_the_configured_bind() {
        assert_eq!(
            rtsp_url(
                Some("rtsp://spy.example:8554"),
                "0.0.0.0:8554",
                None,
                "cam",
                "tok"
            ),
            "rtsp://cam:tok@spy.example:8554/live/cam"
        );
        assert_eq!(
            rtsp_url(None, "192.168.0.10:8554", None, "cam", "tok"),
            "rtsp://cam:tok@192.168.0.10:8554/live/cam"
        );
        // An unspecified bind host uses the request host when available.
        assert_eq!(
            rtsp_url(None, "0.0.0.0:8554", Some("spy.lan:8787"), "cam", "tok"),
            "rtsp://cam:tok@spy.lan:8554/live/cam"
        );
        assert_eq!(
            rtsp_url(None, "0.0.0.0:8554", None, "cam", "tok"),
            "rtsp://cam:tok@127.0.0.1:8554/live/cam"
        );
        // A public URL that already carries credentials keeps one userinfo.
        assert_eq!(
            rtsp_url(
                Some("rtsp://old:pw@spy.example:8554"),
                "0.0.0.0:8554",
                None,
                "cam",
                "tok"
            ),
            "rtsp://cam:tok@spy.example:8554/live/cam"
        );
    }

    #[cfg_attr(test, test)]
    fn publish_tokens_accept_signed_and_reject_wrong_ones() {
        let auth = TokenAuthenticator::new("secret");
        let key = stream_key("cam");
        let token = mint_publish_token("secret", "cam", 9_999_999_999);
        assert!(auth.verify(&key, &token).is_ok());
        // Wrong stream, wrong secret, and an expired token are all rejected.
        assert!(auth.verify(&stream_key("other"), &token).is_err());
        assert!(TokenAuthenticator::new("wrong")
            .verify(&key, &token)
            .is_err());
        let expired = mint_publish_token("secret", "cam", 1);
        assert!(auth.verify(&key, &expired).is_err());
    }

    #[cfg_attr(test, test)]
    fn media_info_json_has_urls_and_audio_flags() {
        let mut cfg = config();
        cfg.public_base_url = Some("https://spy.example/".into());
        cfg.public_rtsp_url = Some("rtsp://spy.example:8554".into());
        let info = MediaInfo::new(&cfg, "tok", "cam", None, now_unix_secs());
        assert!(
            info.hls_url
                .starts_with("https://spy.example/media/hls/cam/"),
            "unexpected hls_url: {}",
            info.hls_url
        );
        assert!(
            info.hls_url.ends_with("/index.m3u8"),
            "unexpected hls_url: {}",
            info.hls_url
        );
        assert!(
            !info.hls_url.contains("tok"),
            "master token leaked into hls_url"
        );
        assert!(
            info.snapshot_url
                .starts_with("https://spy.example/api/agents/cam/snapshot?token="),
            "unexpected snapshot_url: {}",
            info.snapshot_url
        );
        assert!(
            !info.snapshot_url.contains("token=tok"),
            "master token leaked into snapshot_url: {}",
            info.snapshot_url
        );
        assert!(info.audio.hls);
        assert!(info.audio.rtsp);

        // The RTSP URL carries a signed agent-scoped token, never "tok".
        assert!(
            info.rtsp_url.starts_with("rtsp://cam:"),
            "unexpected rtsp_url: {}",
            info.rtsp_url
        );
        assert!(!info.rtsp_url.contains("tok"), "master token leaked");
        let playback = rtsp_userinfo_token(&info.rtsp_url).expect("userinfo token");
        assert!(TokenAuthenticator::new("tok")
            .verify(&playback_signing_key("cam"), &playback)
            .is_ok());
        // The playback domain is not the publish domain: this URL cannot publish.
        assert!(TokenAuthenticator::new("tok")
            .verify(&stream_key("cam"), &playback)
            .is_err());

        // All three viewer URLs share the one minted playback token.
        let hls = hls_token(&info.hls_url).expect("hls token");
        let snapshot = info
            .snapshot_url
            .rsplit_once("token=")
            .expect("snapshot token")
            .1;
        assert_eq!(hls, playback);
        assert_eq!(snapshot, playback);

        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["agent_id"], "cam");
        assert_eq!(value["audio"]["hls"], true);
        assert_eq!(value["audio"]["rtsp"], true);
        assert_eq!(value["hls_url"], info.hls_url.as_str());
        assert_eq!(value["snapshot_url"], info.snapshot_url.as_str());
    }

    #[cfg_attr(test, test)]
    fn media_info_is_relative_without_public_origins() {
        let info = MediaInfo::new(
            &config(),
            "tok",
            "cam",
            Some("spy.lan:8787"),
            now_unix_secs(),
        );
        assert!(info.hls_url.starts_with("/media/hls/cam/"));
        assert!(info.hls_url.ends_with("/index.m3u8"));
        assert!(!info.hls_url.contains("tok"));
        assert!(info
            .snapshot_url
            .starts_with("/api/agents/cam/snapshot?token="));
        assert!(!info.snapshot_url.contains("token=tok"));
        assert!(
            info.rtsp_url.starts_with("rtsp://cam:"),
            "unexpected rtsp_url: {}",
            info.rtsp_url
        );
        assert!(info.rtsp_url.ends_with("@127.0.0.1:8554/live/cam"));
        assert!(!info.rtsp_url.contains("tok"));
        let playback = rtsp_userinfo_token(&info.rtsp_url).expect("userinfo token");
        assert!(TokenAuthenticator::new("tok")
            .verify(&playback_signing_key("cam"), &playback)
            .is_ok());
        assert_eq!(hls_token(&info.hls_url).as_deref(), Some(playback.as_str()));
        assert!(
            info.whep_url.is_none(),
            "whep_url must be absent when webrtc is disabled"
        );
        let value = serde_json::to_value(&info).unwrap();
        assert!(
            value.get("whep_url").is_none(),
            "disabled media info must not serialize a whep_url: {value}"
        );
    }

    /// The WHEP URL embeds the same agent-scoped playback token as the other
    /// viewer URLs, never the master token, and only exists in a webrtc build
    /// with `webrtc_enabled`.
    #[cfg(feature = "webrtc")]
    #[cfg_attr(test, test)]
    fn media_info_whep_url_carries_a_scoped_token_not_the_master() {
        let mut cfg = config();
        cfg.webrtc_enabled = true;
        cfg.webrtc_bind_ip = Some("127.0.0.1".into());
        cfg.public_base_url = Some("https://spy.example/".into());
        let info = MediaInfo::new(&cfg, "master-secret", "cam", None, now_unix_secs());
        let url = info.whep_url.clone().expect("whep_url should be present");
        assert_eq!(
            url,
            format!(
                "https://spy.example/media/whep/cam/{}",
                whep_token(&url).unwrap()
            )
        );
        assert!(url.starts_with("https://spy.example/media/whep/cam/"));
        assert!(!url.contains("master-secret"), "master token leaked: {url}");
        let token = whep_token(&url).expect("whep token");
        assert!(TokenAuthenticator::new("master-secret")
            .verify(&playback_signing_key("cam"), &token)
            .is_ok());
        assert!(TokenAuthenticator::new("master-secret")
            .verify(&stream_key("cam"), &token)
            .is_err());
        let value = serde_json::to_value(&info).unwrap();
        assert_eq!(value["whep_url"], url.as_str());

        // Relative when no public origin is configured.
        cfg.public_base_url = None;
        let info = MediaInfo::new(&cfg, "master-secret", "cam", None, now_unix_secs());
        assert!(info
            .whep_url
            .as_deref()
            .unwrap_or_default()
            .starts_with("/media/whep/cam/"));
    }

    #[cfg_attr(test, test)]
    fn viewer_hls_and_snapshot_urls_carry_scoped_tokens_not_the_master() {
        let secret = "master-secret";
        let playback = mint_playback_token(secret, "cam", 0, now_unix_secs());
        let auth = TokenAuthenticator::new(secret);

        // Every HLS file URL a viewer can fetch — master playlist, media
        // playlist, and a segment — embeds the scoped playback token, never the
        // master token, and is not a publish credential.
        for file in ["master.m3u8", "index.m3u8", "seg0.ts"] {
            for base in [None, Some("https://spy.example/")] {
                let url = hls_url(base, "cam", &playback, file);
                assert!(
                    url.contains(&playback),
                    "URL missing the playback token: {url}"
                );
                assert!(
                    !url.contains(secret),
                    "master token leaked into HLS URL: {url}"
                );
                let token = hls_token(&url).expect("hls token");
                assert!(auth.verify(&playback_signing_key("cam"), &token).is_ok());
                assert!(auth.verify(&stream_key("cam"), &token).is_err());
            }
        }

        // The snapshot URL carries the same scoped token as `?token=`.
        for base in [None, Some("https://spy.example/")] {
            let url = snapshot_url(base, "cam", &playback);
            assert!(
                url.contains(&format!("?token={playback}")),
                "snapshot URL missing the playback token: {url}"
            );
            assert!(
                !url.contains(secret),
                "master token leaked into snapshot URL: {url}"
            );
            let token = url.rsplit_once("token=").expect("snapshot token").1;
            assert!(auth.verify(&playback_signing_key("cam"), token).is_ok());
            assert!(auth.verify(&stream_key("cam"), token).is_err());
        }
    }

    #[cfg_attr(test, test)]
    fn playback_token_verification_accepts_own_and_rejects_others() {
        let secret = "master-secret";
        let own = mint_playback_token(secret, "cam", 0, now_unix_secs());
        let other = mint_playback_token(secret, "other", 0, now_unix_secs());
        let publish = mint_publish_token(secret, "cam", 9_999_999_999);

        assert!(verify_playback_token(secret, "cam", &own));
        // The master token, a publish token, another agent's playback token,
        // an empty token, and a token minted with a different secret all fail.
        assert!(!verify_playback_token(secret, "cam", secret));
        assert!(!verify_playback_token(secret, "cam", &publish));
        assert!(!verify_playback_token(secret, "cam", &other));
        assert!(!verify_playback_token(secret, "cam", ""));
        assert!(!verify_playback_token("wrong-secret", "cam", &own));
    }

    #[cfg_attr(test, test)]
    fn publish_url_uses_the_public_origin_or_derives_from_the_bind() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let mut cfg = config();
        cfg.public_rtmp_url = Some("rtmp://spy.example:1935/".into());
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        assert!(
            url.starts_with("rtmp://spy.example:1935/live/cam?token="),
            "unexpected url: {url}"
        );

        // A concrete bind host and port are used verbatim.
        cfg.public_rtmp_url = None;
        cfg.rtmp_bind = "192.168.0.10:19350".into();
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        assert!(url.starts_with("rtmp://192.168.0.10:19350/live/cam?token="));

        // An unspecified bind host borrows the request Host header's host but
        // keeps the configured RTMP port.
        cfg.rtmp_bind = "0.0.0.0:1935".into();
        let url = publish_url(&cfg, "secret", "cam", Some("spy.lan:8787"), now).unwrap();
        assert!(url.starts_with("rtmp://spy.lan:1935/live/cam?token="));

        // IPv6 fallback hosts are bracketed; IPv6 binds are bracketed too.
        let url = publish_url(&cfg, "secret", "cam", Some("[fd00::1]:8787"), now).unwrap();
        assert!(url.starts_with("rtmp://[fd00::1]:1935/live/cam?token="));
        cfg.rtmp_bind = "[::1]:1935".into();
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        assert!(url.starts_with("rtmp://[::1]:1935/live/cam?token="));

        // A missing Host falls back to loopback.
        cfg.rtmp_bind = "0.0.0.0:1935".into();
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        assert!(url.starts_with("rtmp://127.0.0.1:1935/live/cam?token="));

        // Bad ids and unparseable binds fail without leaking a token.
        assert!(publish_url(&cfg, "secret", "../cam", None, now).is_err());
        cfg.rtmp_bind = "not-an-address".into();
        let err = publish_url(&cfg, "secret", "cam", None, now).unwrap_err();
        assert!(!format!("{err:#}").contains("token="));
    }

    #[cfg_attr(test, test)]
    fn publish_url_tokens_verify_and_expire() {
        let cfg = config();
        let auth = TokenAuthenticator::new("secret");
        let key = stream_key("cam");

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        let token = url.rsplit_once("token=").unwrap().1;
        assert!(
            auth.verify(&key, token).is_ok(),
            "fresh publish token must verify"
        );

        // A token minted from an old timestamp is expired (bounded lifetime).
        let old = publish_url(&cfg, "secret", "cam", None, 0).unwrap();
        let old_token = old.rsplit_once("token=").unwrap().1;
        assert!(
            auth.verify(&key, old_token).is_err(),
            "publish token must expire"
        );
    }

    #[cfg_attr(test, test)]
    fn publish_urls_are_redacted_for_logs() {
        let url = "rtmp://spy.lan:1935/live/cam?token=supersecret";
        let redacted = redact_publish_url(url);
        assert!(!redacted.contains("supersecret"));
        assert_eq!(redacted, "rtmp://spy.lan:1935/live/cam?token=REDACTED");
        // The scheme does not matter: rtmps URLs redact the same way.
        let tls = "rtmps://spy.lan:1936/live/cam?token=supersecret";
        let redacted_tls = redact_publish_url(tls);
        assert!(!redacted_tls.contains("supersecret"));
        assert_eq!(redacted_tls, "rtmps://spy.lan:1936/live/cam?token=REDACTED");
        // A URL with no token is unchanged.
        assert_eq!(
            redact_publish_url("rtmp://spy.lan:1935/live/cam"),
            "rtmp://spy.lan:1935/live/cam"
        );
    }

    #[cfg_attr(test, test)]
    fn publish_url_uses_rtmps_when_rtmps_bind_is_set() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let mut cfg = config();
        cfg.rtmps_bind = Some("127.0.0.1:1936".into());
        cfg.public_rtmps_url = Some("rtmps://spy.example:1936/".into());
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        assert!(
            url.starts_with("rtmps://spy.example:1936/live/cam?token="),
            "unexpected url: {url}"
        );

        // A concrete rtmps_bind is used verbatim when no public origin is set.
        cfg.public_rtmps_url = None;
        cfg.rtmps_bind = Some("192.168.0.10:19360".into());
        let url = publish_url(&cfg, "secret", "cam", None, now).unwrap();
        assert!(url.starts_with("rtmps://192.168.0.10:19360/live/cam?token="));

        // A wildcard rtmps_bind borrows the request Host and keeps the TLS port.
        cfg.rtmps_bind = Some("0.0.0.0:1936".into());
        let url = publish_url(&cfg, "secret", "cam", Some("spy.lan:8787"), now).unwrap();
        assert!(url.starts_with("rtmps://spy.lan:1936/live/cam?token="));

        // The minted token still verifies against the agent's stream key.
        let token = url.rsplit_once("token=").unwrap().1;
        assert!(
            TokenAuthenticator::new("secret")
                .verify(&stream_key("cam"), token)
                .is_ok(),
            "rtmps publish token must verify"
        );
    }

    #[cfg_attr(test, test)]
    fn tls_binds_require_a_server_config() {
        let plain = config();
        assert!(validate_tls_binds(&plain, false).is_ok());
        assert!(validate_tls_binds(&plain, true).is_ok());

        let mut rtmps = config();
        rtmps.rtmps_bind = Some("0.0.0.0:1936".into());
        assert!(validate_tls_binds(&rtmps, false).is_err());
        assert!(validate_tls_binds(&rtmps, true).is_ok());

        let mut rtsps = config();
        rtsps.rtsps_bind = Some("0.0.0.0:8322".into());
        assert!(validate_tls_binds(&rtsps, false).is_err());
        assert!(validate_tls_binds(&rtsps, true).is_ok());
    }

    fn gate_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    #[cfg_attr(test, test)]
    fn rtsp_gate_denies_without_a_token() {
        let gate = egress_gate("server-token");
        gate_runtime().block_on(async {
            assert!(!gate(stream_key("cam"), None, None).await);
            // An empty string is also no token.
            assert!(!gate(stream_key("cam"), Some(String::new()), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn rtsp_gate_denies_a_token_for_another_agent() {
        let gate = egress_gate("server-token");
        let other = mint_playback_token("server-token", "other", 0, now_unix_secs());
        gate_runtime().block_on(async {
            assert!(!gate(stream_key("cam"), Some(other), None).await);
            // A token minted for the right agent but the wrong app is denied.
            let right_agent = mint_playback_token("server-token", "cam", 0, now_unix_secs());
            let wrong_app = StreamKey::new("elsewhere", "cam");
            assert!(!gate(wrong_app, Some(right_agent), None).await);
            // An invalid agent id is denied even with the raw shared token.
            let bad_key = StreamKey::new(APP_NAME, ".hidden");
            assert!(!gate(bad_key, Some("server-token".to_string()), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn rtsp_gate_allows_the_right_pair() {
        let gate = egress_gate("server-token");
        let signed = mint_playback_token("server-token", "cam", 0, now_unix_secs());
        gate_runtime().block_on(async {
            // The raw server shared token (the HLS-consistent master credential).
            assert!(gate(stream_key("cam"), Some("server-token".to_string()), None).await);
            // A signed playback token minted for exactly this agent.
            assert!(gate(stream_key("cam"), Some(signed), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn playback_tokens_and_publish_tokens_do_not_interchange() {
        // Both are HMAC-signed with the same secret over the same
        // `app/stream:expiry` message, so the signing domain is what keeps a
        // playback URL from doubling as a publish credential.
        let playback = mint_playback_token("server-token", "cam", 0, now_unix_secs());
        let publish = mint_publish_token("server-token", "cam", 9_999_999_999);
        let auth = TokenAuthenticator::new("server-token");

        // The publish path (arcly's builder authenticator, keyed on live/<agent>)
        // rejects a playback token.
        assert!(auth.verify(&stream_key("cam"), &playback).is_err());
        assert!(auth.verify(&stream_key("cam"), &publish).is_ok());

        // The gate rejects a publish token.
        let gate = egress_gate("server-token");
        gate_runtime().block_on(async {
            assert!(!gate(stream_key("cam"), Some(publish), None).await);
            assert!(gate(stream_key("cam"), Some(playback), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn rtsp_gate_accepts_the_master_token() {
        // Admin/back-compat path: the master token still plays, but it must
        // never be the token embedded in a URL the server returns.
        let gate = egress_gate("server-token");
        gate_runtime().block_on(async {
            assert!(gate(stream_key("cam"), Some("server-token".to_string()), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn playback_token_charset_is_userinfo_safe() {
        for (agent, ttl, now) in [
            ("cam", 0u64, now_unix_secs()),
            ("cam", 3600, now_unix_secs()),
            ("kid-pc", 60, 1),
        ] {
            let token = mint_playback_token("secret", agent, ttl, now);
            assert!(
                token
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b) || b == b':'),
                "playback token must stay within [0-9a-f:] for RTSP userinfo: {token:?}"
            );
        }
    }

    #[cfg_attr(test, test)]
    fn playback_token_plays_its_own_agent_and_not_others() {
        let gate = egress_gate("server-token");
        let token = mint_playback_token("server-token", "cam", 0, now_unix_secs());
        gate_runtime().block_on(async {
            assert!(gate(stream_key("cam"), Some(token.clone()), None).await);
            assert!(!gate(stream_key("other"), Some(token), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn playback_token_expiry_semantics() {
        let gate = egress_gate("server-token");
        // ttl = 0 mints a non-expiring token (u64::MAX expiry).
        let never = mint_playback_token("server-token", "cam", 0, now_unix_secs());
        // A token minted with an ancient clock is already expired.
        let expired = mint_playback_token("server-token", "cam", 60, 1);
        gate_runtime().block_on(async {
            assert!(
                gate(stream_key("cam"), Some(never), None).await,
                "non-expiring token must play"
            );
            assert!(
                !gate(stream_key("cam"), Some(expired), None).await,
                "expired token must be rejected"
            );
        });
    }

    #[cfg_attr(test, test)]
    fn media_info_rtsp_url_carries_a_non_master_token() {
        let mut cfg = config();
        cfg.public_rtsp_url = Some("rtsp://spy.example:8554".into());
        let info = MediaInfo::new(&cfg, "master-secret", "cam", None, now_unix_secs());
        assert!(
            !info.rtsp_url.contains("master-secret"),
            "master token leaked into rtsp_url: {}",
            info.rtsp_url
        );
        let playback = rtsp_userinfo_token(&info.rtsp_url).expect("rtsp_url userinfo token");
        assert_ne!(playback, "master-secret");
        let auth = TokenAuthenticator::new("master-secret");
        assert!(auth.verify(&playback_signing_key("cam"), &playback).is_ok());
        assert!(auth
            .verify(&playback_signing_key("other"), &playback)
            .is_err());
        // Not a publish credential for that agent.
        assert!(auth.verify(&stream_key("cam"), &playback).is_err());
    }

    #[cfg_attr(test, test)]
    fn playback_token_url_userinfo_round_trips_through_the_gate() {
        let cfg = config();
        let token = mint_playback_token("server-token", "cam", 0, now_unix_secs());
        let url = rtsp_url(
            cfg.public_rtsp_url.as_deref(),
            &cfg.rtsp_bind,
            None,
            "cam",
            &token,
        );
        // Round-trip the exact URL: extract the credential the way the vendored
        // RTSP egress parses Basic auth (first `:` splits user/pass), then feed
        // that token back through the gate.
        let presented = rtsp_userinfo_token(&url).expect("userinfo token");
        let gate = egress_gate("server-token");
        gate_runtime().block_on(async {
            assert!(gate(stream_key("cam"), Some(presented.clone()), None).await);
            assert!(!gate(stream_key("other"), Some(presented), None).await);
        });
    }

    #[cfg_attr(test, test)]
    fn playback_token_ttl_validation_rejects_overflow() {
        assert!(validate_playback_token_ttl(0).is_ok());
        assert!(validate_playback_token_ttl(3600).is_ok());

        let ok = config();
        assert!(ok.validate().is_ok());

        let mut bad = config();
        bad.playback_token_ttl_secs = u64::MAX;
        let err = bad.validate().unwrap_err();
        assert!(
            format!("{err:#}").contains("playback_token_ttl_secs"),
            "error should name the key: {err:#}"
        );
    }

    /// Real engine start/stop. Off by default so the normal suite binds no
    /// ports; set `SCREEN_SPY_MEDIA_ENGINE_TEST=1` to run it.
    #[cfg_attr(test, test)]
    fn engine_starts_and_stops_when_enabled() {
        if std::env::var_os("SCREEN_SPY_MEDIA_ENGINE_TEST").is_none() {
            println!(
                "SKIP  media::engine_starts_and_stops_when_enabled \
                 (set SCREEN_SPY_MEDIA_ENGINE_TEST=1 to run)"
            );
            return;
        }
        let dir = std::env::temp_dir().join(format!(
            "screen-spy-media-engine-test-{}",
            std::process::id()
        ));
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");
        runtime.block_on(async {
            let cfg = MediaConfig {
                enabled: true,
                rtmp_bind: "127.0.0.1:0".into(),
                rtsp_bind: "127.0.0.1:0".into(),
                rtmps_bind: None,
                rtsps_bind: None,
                hls_dir: dir.clone(),
                public_base_url: None,
                public_rtsp_url: None,
                public_rtmp_url: None,
                public_rtmps_url: None,
                playback_token_ttl_secs: 0,
                webrtc_enabled: false,
                webrtc_bind_ip: None,
            };
            let token = CancellationToken::new();
            let plane =
                MediaPlane::start(cfg, "secret", token.clone(), None).expect("media plane start");
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(!plane.failed(), "media listeners failed to start");
            token.cancel();
            plane.join().await;
        });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            (
                "media_config_defaults_are_off_and_safe",
                media_config_defaults_are_off_and_safe,
            ),
            (
                "media_config_parses_partial_table",
                media_config_parses_partial_table,
            ),
            (
                "webrtc_config_requires_the_feature_and_a_reachable_bind_ip",
                webrtc_config_requires_the_feature_and_a_reachable_bind_ip,
            ),
            (
                "agent_ids_are_one_safe_path_component",
                agent_ids_are_one_safe_path_component,
            ),
            ("hls_filenames_are_strict", hls_filenames_are_strict),
            (
                "hls_paths_stay_under_the_stream_directory",
                hls_paths_stay_under_the_stream_directory,
            ),
            (
                "scan_next_segment_seq_is_none_for_missing_and_empty_dirs",
                scan_next_segment_seq_is_none_for_missing_and_empty_dirs,
            ),
            (
                "scan_next_segment_seq_returns_highest_plus_one_across_gaps",
                scan_next_segment_seq_returns_highest_plus_one_across_gaps,
            ),
            (
                "scan_next_segment_seq_ignores_junk_names",
                scan_next_segment_seq_ignores_junk_names,
            ),
            (
                "scan_next_segment_seq_caps_absurd_numbers",
                scan_next_segment_seq_caps_absurd_numbers,
            ),
            (
                "hls_urls_are_relative_without_a_public_origin",
                hls_urls_are_relative_without_a_public_origin,
            ),
            (
                "rtsp_urls_use_public_origin_or_the_configured_bind",
                rtsp_urls_use_public_origin_or_the_configured_bind,
            ),
            (
                "publish_tokens_accept_signed_and_reject_wrong_ones",
                publish_tokens_accept_signed_and_reject_wrong_ones,
            ),
            (
                "media_info_json_has_urls_and_audio_flags",
                media_info_json_has_urls_and_audio_flags,
            ),
            (
                "media_info_is_relative_without_public_origins",
                media_info_is_relative_without_public_origins,
            ),
            #[cfg(feature = "webrtc")]
            (
                "whep_session_ids_and_cap_are_bounded",
                whep_session_ids_and_cap_are_bounded,
            ),
            #[cfg(feature = "webrtc")]
            (
                "media_info_whep_url_carries_a_scoped_token_not_the_master",
                media_info_whep_url_carries_a_scoped_token_not_the_master,
            ),
            (
                "viewer_hls_and_snapshot_urls_carry_scoped_tokens_not_the_master",
                viewer_hls_and_snapshot_urls_carry_scoped_tokens_not_the_master,
            ),
            (
                "playback_token_verification_accepts_own_and_rejects_others",
                playback_token_verification_accepts_own_and_rejects_others,
            ),
            (
                "publish_url_uses_the_public_origin_or_derives_from_the_bind",
                publish_url_uses_the_public_origin_or_derives_from_the_bind,
            ),
            (
                "publish_url_tokens_verify_and_expire",
                publish_url_tokens_verify_and_expire,
            ),
            (
                "publish_urls_are_redacted_for_logs",
                publish_urls_are_redacted_for_logs,
            ),
            (
                "publish_url_uses_rtmps_when_rtmps_bind_is_set",
                publish_url_uses_rtmps_when_rtmps_bind_is_set,
            ),
            (
                "tls_binds_require_a_server_config",
                tls_binds_require_a_server_config,
            ),
            (
                "rtsp_gate_denies_without_a_token",
                rtsp_gate_denies_without_a_token,
            ),
            (
                "rtsp_gate_denies_a_token_for_another_agent",
                rtsp_gate_denies_a_token_for_another_agent,
            ),
            (
                "rtsp_gate_allows_the_right_pair",
                rtsp_gate_allows_the_right_pair,
            ),
            (
                "playback_tokens_and_publish_tokens_do_not_interchange",
                playback_tokens_and_publish_tokens_do_not_interchange,
            ),
            (
                "rtsp_gate_accepts_the_master_token",
                rtsp_gate_accepts_the_master_token,
            ),
            (
                "playback_token_charset_is_userinfo_safe",
                playback_token_charset_is_userinfo_safe,
            ),
            (
                "playback_token_plays_its_own_agent_and_not_others",
                playback_token_plays_its_own_agent_and_not_others,
            ),
            (
                "playback_token_expiry_semantics",
                playback_token_expiry_semantics,
            ),
            (
                "media_info_rtsp_url_carries_a_non_master_token",
                media_info_rtsp_url_carries_a_non_master_token,
            ),
            (
                "playback_token_url_userinfo_round_trips_through_the_gate",
                playback_token_url_userinfo_round_trips_through_the_gate,
            ),
            (
                "playback_token_ttl_validation_rejects_overflow",
                playback_token_ttl_validation_rejects_overflow,
            ),
            (
                "engine_starts_and_stops_when_enabled",
                engine_starts_and_stops_when_enabled,
            ),
        ]
    }
}

#[cfg(feature = "test-support")]
pub fn test_cases() -> Vec<(&'static str, fn())> {
    let mut cases = supervisor::cases();
    cases.extend(tests::cases());
    cases
}
