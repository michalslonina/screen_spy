//! WHEP egress server: arcly RTMP ingest + a minimal WHEP signaling host.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use arcly_stream::auth::EgressGate;
use arcly_stream::protocol::rtmp::RtmpHandler;
use arcly_stream::protocol::webrtc::{parse_trickle, DtlsSrtpTransport, WhepEndpoint};
use arcly_stream::{
    AppName, AppSpec, Engine, PlaybackRegistry, StreamError, StreamKey, TokenAuthenticator,
};
use arcly_stream_webrtc::Str0mTransport;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::Router;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tracing::{info, warn};

/// Application every live stream is published under (matches screen-spy).
pub const APP_NAME: &str = "live";
/// Separate signing domain for playback tokens (matches screen-spy).
pub const PLAYBACK_TOKEN_APP: &str = "screen-spy-play";

pub struct ServeOpts {
    pub rtmp_port: u16,
    pub whep_port: u16,
    pub bind_ip: IpAddr,
    pub secret: String,
    pub agent: String,
}

struct Session {
    transport: Arc<dyn DtlsSrtpTransport>,
    pump: JoinHandle<()>,
}

struct AppState {
    endpoint: WhepEndpoint,
    engine: Arc<Engine>,
    sessions: tokio::sync::Mutex<HashMap<String, Session>>,
    next_session: AtomicU64,
    bind_ip: IpAddr,
}

fn valid_agent_id(agent: &str) -> bool {
    !agent.is_empty()
        && agent.len() <= 128
        && !agent.contains('/')
        && !agent.contains('\\')
        && agent != "."
        && agent != ".."
}

fn build_gate(secret: String) -> EgressGate {
    Arc::new(move |key, token, _peer| {
        let secret = secret.clone();
        Box::pin(async move {
            if key.app.as_str() != APP_NAME {
                return false;
            }
            let agent = key.stream_id.as_str();
            if !valid_agent_id(agent) {
                return false;
            }
            let Some(token) = token else {
                return false;
            };
            // The master shared secret is accepted for the admin/back-compat
            // path; viewers use a signed, agent-scoped playback token.
            if token == secret {
                return true;
            }
            TokenAuthenticator::new(secret.as_str())
                .verify(
                    &StreamKey::new(PLAYBACK_TOKEN_APP, agent.to_string()),
                    &token,
                )
                .is_ok()
        })
    })
}

/// Serve until SIGINT/SIGTERM. Prints the machine-readable readiness lines the
/// gate parses (`READY ...`, `TOKEN ...`, `AGENT ...`).
pub async fn run(opts: ServeOpts) -> Result<()> {
    let rtmp_port = if opts.rtmp_port == 0 {
        free_port(opts.bind_ip)?
    } else {
        opts.rtmp_port
    };
    let rtmp_addr = SocketAddr::new(opts.bind_ip, rtmp_port);

    let engine = Engine::builder()
        .application(
            AppSpec::new(APP_NAME)
                .gop_cache(120)
                .broadcast_capacity(4096),
        )
        .protocol(RtmpHandler::new(rtmp_addr))
        .build();

    let playback: Arc<dyn PlaybackRegistry> = engine.clone();
    let endpoint = WhepEndpoint::new(playback).with_gate(build_gate(opts.secret.clone()));

    let token = TokenAuthenticator::new(opts.secret.as_str()).sign(
        &StreamKey::new(PLAYBACK_TOKEN_APP, opts.agent.clone()),
        u64::MAX,
    );

    let listener = tokio::net::TcpListener::bind((opts.bind_ip, opts.whep_port))
        .await
        .with_context(|| format!("binding WHEP HTTP listener on {}", opts.bind_ip))?;
    let whep_addr = listener.local_addr()?;

    let state = Arc::new(AppState {
        endpoint,
        engine: engine.clone(),
        sessions: tokio::sync::Mutex::new(HashMap::new()),
        next_session: AtomicU64::new(1),
        bind_ip: opts.bind_ip,
    });

    let app = Router::new()
        .route("/media/whep/{agent}/{token}", post(post_whep))
        .route(
            "/media/whep/{agent}/{token}/{session}",
            patch(patch_whep).delete(delete_whep),
        )
        .route("/health", get(health))
        .with_state(state.clone());

    let engine_shutdown = CancellationToken::new();
    let engine_task = {
        let engine = engine.clone();
        let token = engine_shutdown.clone();
        tokio::spawn(async move {
            if let Err(err) = engine.serve_registered(token).await {
                eprintln!("FATAL rtmp ingest: {err}");
                std::process::exit(2);
            }
        })
    };

    // Give the engine driver a moment to bind its listener before the gate
    // starts ffmpeg; the gate also waits on the port.
    tokio::time::sleep(Duration::from_millis(200)).await;

    println!("READY rtmp={rtmp_addr} whep=http://{whep_addr}");
    println!("TOKEN {token}");
    println!("AGENT {}", opts.agent);
    info!(rtmp = %rtmp_addr, whep = %whep_addr, "whep-live ready");

    let serve = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    );
    tokio::select! {
        r = serve => { r.context("WHEP HTTP server")?; }
        r = engine_task => {
            match r {
                Ok(()) => {}
                Err(e) => return Err(anyhow::anyhow!("engine task join error: {e}")),
            }
        }
        _ = shutdown_signal() => {
            info!("shutdown signal received");
            engine_shutdown.cancel();
        }
    }
    Ok(())
}

async fn post_whep(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path((agent, token)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return (StatusCode::BAD_REQUEST, "empty SDP offer").into_response();
    }
    if !valid_agent_id(&agent) {
        return (StatusCode::BAD_REQUEST, "invalid agent id").into_response();
    }
    let offer = match std::str::from_utf8(&body) {
        Ok(s) => s.to_string(),
        Err(_) => return (StatusCode::BAD_REQUEST, "SDP offer is not UTF-8").into_response(),
    };

    let key = StreamKey::new(APP_NAME, agent.clone());
    let transport: Arc<dyn DtlsSrtpTransport> =
        Arc::new(Str0mTransport::new(state.bind_ip));

    match state
        .endpoint
        .accept_offer_gated(&offer, key, Some(token.clone()), Some(peer), transport.clone())
        .await
    {
        Ok((resource, answer)) => {
            if answer.is_empty() {
                return (StatusCode::BAD_REQUEST, "transport produced no SDP answer")
                    .into_response();
            }
            let session_id = state.next_session.fetch_add(1, Ordering::Relaxed);
            let session_id = format!("{session_id:x}");
            let pump = tokio::spawn(async move {
                if let Err(err) = resource.pump().await {
                    warn!(error = %err, "WHEP egress pump ended with error");
                }
            });
            state.sessions.lock().await.insert(
                session_id.clone(),
                Session {
                    transport,
                    pump,
                },
            );
            let location = format!("/media/whep/{agent}/{token}/{session_id}");
            info!(%agent, session = %session_id, peer = %peer, "WHEP session accepted");
            (
                StatusCode::CREATED,
                [
                    (header::CONTENT_TYPE, "application/sdp".to_string()),
                    (header::LOCATION, location),
                ],
                answer,
            )
                .into_response()
        }
        Err(StreamError::Unauthorized(msg)) => {
            warn!(%agent, %peer, "WHEP denied: {msg}");
            (StatusCode::UNAUTHORIZED, "unauthorized").into_response()
        }
        Err(StreamError::Protocol { detail, .. }) => {
            warn!(%agent, %peer, "WHEP bad offer: {detail}");
            (StatusCode::BAD_REQUEST, format!("bad SDP offer: {detail}")).into_response()
        }
        Err(err) => {
            warn!(%agent, %peer, error = %err, "WHEP offer failed");
            (StatusCode::BAD_REQUEST, format!("offer rejected: {err}")).into_response()
        }
    }
}

async fn patch_whep(
    State(state): State<Arc<AppState>>,
    Path((_agent, _token, session_id)): Path<(String, String, String)>,
    body: Bytes,
) -> Response {
    let transport = {
        let sessions = state.sessions.lock().await;
        match sessions.get(&session_id) {
            Some(s) => s.transport.clone(),
            None => return (StatusCode::NOT_FOUND, "no such session").into_response(),
        }
    };
    let fragment = String::from_utf8_lossy(&body);
    let candidates = parse_trickle(&fragment);
    let mut added = 0usize;
    for c in candidates {
        if c.is_end_of_candidates() {
            continue;
        }
        if let Err(err) = transport.add_remote_candidate(&c.candidate).await {
            warn!(session = %session_id, error = %err, "trickle candidate rejected");
            return (StatusCode::BAD_REQUEST, "bad ICE candidate").into_response();
        }
        added += 1;
    }
    info!(session = %session_id, added, "WHEP trickle PATCH");
    (StatusCode::OK, format!("added={added}")).into_response()
}

async fn delete_whep(
    State(state): State<Arc<AppState>>,
    Path((_agent, _token, session_id)): Path<(String, String, String)>,
) -> Response {
    let removed = state.sessions.lock().await.remove(&session_id);
    match removed {
        Some(session) => {
            session.pump.abort();
            // Aborting the pump drops its `Arc<dyn DtlsSrtpTransport>`; dropping
            // this last session handle then drops `Str0mTransport`, whose `Drop`
            // cancels the str0m driver.
            drop(session.transport);
            info!(session = %session_id, "WHEP session deleted");
            (StatusCode::OK, "deleted").into_response()
        }
        None => (StatusCode::NOT_FOUND, "no such session").into_response(),
    }
}

async fn health(State(state): State<Arc<AppState>>) -> Response {
    let live = state
        .engine
        .list_streams(&AppName::from(APP_NAME))
        .map(|ids| {
            ids.iter()
                .map(|id| format!("\"{}\"", id.as_str()))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_default();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        format!("{{\"app\":\"{APP_NAME}\",\"live\":[{live}]}}"),
    )
        .into_response()
}

/// Reserve an ephemeral loopback port by binding and immediately releasing it.
fn free_port(ip: IpAddr) -> Result<u16> {
    let listener = std::net::TcpListener::bind((ip, 0))
        .with_context(|| format!("reserving an ephemeral port on {ip}"))?;
    Ok(listener.local_addr()?.port())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {}
        _ = term => {}
    }
}
