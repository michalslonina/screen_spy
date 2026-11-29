use std::collections::HashMap;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use screen_spy_proto::{
    parse_file_frame, valid_segment_name, AgentMsg, AgentStatus, Command, FileFrame, ServerMsg,
    UiEvent, UiMsg, FRAME_FILE_CHUNK, FRAME_FILE_END, FRAME_LIVE_AUDIO, FRAME_LIVE_VIDEO,
    MAX_SEGMENT_BYTES, VERSION,
};
use serde::Deserialize;
use tokio::sync::{broadcast, mpsc};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::hub::{
    token_from_headers_or_query, token_matches, AgentHandle, Hub, TransferEvent, COMMAND_TIMEOUT,
};
use screen_spy_media::{
    hls_cache_control, hls_content_type, hls_file_path, valid_hls_file, valid_media_agent_id,
    verify_playback_token,
};
#[cfg(feature = "webrtc")]
use screen_spy_media::{MediaPlane, WhepError};

const INDEX_HTML: &str = include_str!("../static/index.html");

enum Outgoing {
    Text(String),
    Binary(Vec<u8>),
}

struct ActiveWatch {
    agent_id: String,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

pub fn build_router(hub: Arc<Hub>) -> Router {
    let api = Router::new()
        .route("/agents", get(list_agents))
        .route("/agents/{agent_id}/segments", get(list_segments))
        .route("/agents/{agent_id}/logs", get(get_logs))
        .route("/agents/{agent_id}/segments/{name}", get(download_segment))
        .route("/agents/{agent_id}/command", post(post_command))
        .route("/agents/{agent_id}/media", get(get_media))
        .route("/agents/{agent_id}/media/start", post(start_media))
        .route("/agents/{agent_id}/media/stop", post(stop_media))
        .route_layer(middleware::from_fn_with_state(hub.clone(), require_auth));

    let router = Router::new()
        .route("/", get(index))
        .route("/health", get(health))
        .route("/ws", get(ui_ws))
        .route("/agent", get(agent_ws))
        .route("/media/hls/{agent_id}/{token}/{file}", get(hls_file))
        // The snapshot route takes its own viewer-facing auth: the admin CLI
        // sends the master token as `Authorization: Bearer`, while the URL the
        // server returns carries the agent's scoped playback token as `?token=`.
        .route("/api/agents/{agent_id}/snapshot", get(snapshot))
        .nest("/api", api);
    // WHEP (WebRTC) signaling: agent-scoped playback token in the path, like
    // HLS. The routes exist only in a `webrtc` build; a plane without WHEP
    // enabled answers 503.
    #[cfg(feature = "webrtc")]
    let router = router
        .route("/media/whep/{agent_id}/{token}", post(whep_offer_handler))
        .route(
            "/media/whep/{agent_id}/{token}/{session}",
            axum::routing::patch(whep_trickle_handler).delete(whep_delete_handler),
        );
    router.with_state(hub)
}

async fn index() -> impl IntoResponse {
    ([(header::CACHE_CONTROL, "no-store")], Html(INDEX_HTML))
}

async fn health(State(hub): State<Arc<Hub>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "ok": true,
        "version": VERSION,
        "agents": hub.agents.len(),
        "uptime_secs": hub.started.elapsed().as_secs(),
    }))
}

async fn require_auth(State(hub): State<Arc<Hub>>, request: Request, next: Next) -> Response {
    let provided = token_from_headers_or_query(request.headers(), request.uri());
    if token_matches(&hub.token, provided.as_deref()) {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(serde_json::json!({"ok": false, "error": "missing or invalid token"})),
        )
            .into_response()
    }
}

async fn list_agents(State(hub): State<Arc<Hub>>) -> Json<Vec<screen_spy_proto::AgentSummary>> {
    Json(hub.summaries())
}

async fn list_segments(
    State(hub): State<Arc<Hub>>,
    Path(agent_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 1000);
    match hub
        .command(&agent_id, Command::ListSegments { limit }, COMMAND_TIMEOUT)
        .await
    {
        Ok(Some(data)) => Json(data).into_response(),
        Ok(None) => Json(serde_json::json!([])).into_response(),
        Err(err) => bad_gateway(err),
    }
}

async fn get_logs(
    State(hub): State<Arc<Hub>>,
    Path(agent_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    let lines = params
        .get("lines")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    match hub
        .command(&agent_id, Command::GetLogs { lines }, COMMAND_TIMEOUT)
        .await
    {
        Ok(data) => Json(data.unwrap_or(serde_json::json!({"lines": []}))).into_response(),
        Err(err) => bad_gateway(err),
    }
}

async fn post_command(
    State(hub): State<Arc<Hub>>,
    Path(agent_id): Path<String>,
    Json(command): Json<Command>,
) -> Response {
    match hub.command(&agent_id, command, COMMAND_TIMEOUT).await {
        Ok(data) => Json(serde_json::json!({"ok": true, "data": data})).into_response(),
        Err(err) => bad_gateway(err),
    }
}

/// One-shot still. Query parameters are optional; invalid values fall back to
/// the agent's `[snapshot]` defaults rather than failing the request.
///
/// Auth is split by credential position: the admin/control path sends the
/// master token as `Authorization: Bearer` (the CLI snapshot command), while
/// the viewer-facing URL carries the agent's scoped playback token as `?token=`.
/// The master token is rejected in the `?token=` position so it never has to be
/// placed in a viewer-facing URL.
async fn snapshot(
    State(hub): State<Arc<Hub>>,
    Path(agent_id): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    if !valid_media_agent_id(&agent_id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid agent_id");
    }
    let admin = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .map(|token| token_matches(&hub.token, Some(token)))
        .unwrap_or(false);
    let viewer = params
        .get("token")
        .map(|token| verify_playback_token(&hub.token, &agent_id, token))
        .unwrap_or(false);
    if !admin && !viewer {
        return json_error(StatusCode::UNAUTHORIZED, "missing or invalid token");
    }

    let max_width = params
        .get("max_width")
        .and_then(|value| value.parse::<u32>().ok());
    let quality = params
        .get("quality")
        .and_then(|value| value.parse::<u8>().ok());
    let command = Command::Screenshot { max_width, quality };
    match hub.command(&agent_id, command, COMMAND_TIMEOUT).await {
        Ok(Some(data)) => {
            let Some(encoded) = data.get("jpeg_base64").and_then(|value| value.as_str()) else {
                return bad_gateway(format!("agent {agent_id} returned no snapshot image"));
            };
            match BASE64.decode(encoded) {
                Ok(jpeg) => {
                    let mut response = Response::new(Body::from(jpeg));
                    response
                        .headers_mut()
                        .insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
                    response
                        .headers_mut()
                        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
                    response
                }
                Err(err) => bad_gateway(format!("agent {agent_id} returned invalid base64: {err}")),
            }
        }
        Ok(None) => bad_gateway(format!("agent {agent_id} returned no snapshot")),
        Err(err) => bad_gateway(err),
    }
}

/// Live media URLs and audio capabilities. Requires the server token; the
/// returned URLs embed a signed, agent-scoped playback token (HLS in the path,
/// snapshot as `?token=`, RTSP as Basic userinfo), never the master token.
async fn get_media(
    State(hub): State<Arc<Hub>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if !valid_media_agent_id(&agent_id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid agent_id");
    }
    let Some(plane) = hub.media() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "live media plane is not enabled",
        );
    };
    let fallback_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let now_secs = screen_spy_common::now_ms() / 1000;
    let info = plane.media_info(&hub.token, &agent_id, fallback_host, now_secs);
    let mut value = match serde_json::to_value(info) {
        Ok(value) => value,
        Err(err) => {
            warn!(error = %err, "media info serialization failed");
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, "media info unavailable");
        }
    };
    // The agent's current publisher state, when it has reported one. This adds
    // an optional field without changing the existing media-info shape.
    let media_status = hub
        .agents
        .get(&agent_id)
        .and_then(|handle| handle.status.lock().unwrap().media.clone());
    value["media_status"] = serde_json::to_value(media_status).unwrap_or(serde_json::Value::Null);
    Json(value).into_response()
}

/// Optional body for `POST /api/agents/{id}/media/start`; omitted fields take
/// the defaults and every value is clamped before it reaches the agent.
#[derive(Debug, Deserialize, Default)]
#[serde(default)]
struct MediaStartRequest {
    fps: Option<f32>,
    max_width: Option<u32>,
    bitrate_kbps: Option<u32>,
    audio: Option<bool>,
}

/// Start an agent's RTMP publish. The response contains only the agent's
/// status; the minted URL and its token never appear in logs or REST output.
async fn start_media(
    State(hub): State<Arc<Hub>>,
    Path(agent_id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !valid_media_agent_id(&agent_id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid agent_id");
    }
    let request: MediaStartRequest = if body.is_empty() {
        MediaStartRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(request) => request,
            Err(err) => {
                return json_error(
                    StatusCode::BAD_REQUEST,
                    format!("invalid media start body: {err}"),
                )
            }
        }
    };

    let Some(config) = hub.media_config() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "live media plane is not enabled",
        );
    };
    if !config.enabled {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "live media plane is not enabled",
        );
    }

    let fps = request.fps.unwrap_or(10.0).clamp(1.0, 30.0);
    let max_width = request.max_width.unwrap_or(1280).clamp(320, 3840);
    let bitrate_kbps = request.bitrate_kbps.unwrap_or(2500).clamp(200, 20_000);
    let audio = request.audio.unwrap_or(true);
    let fallback_host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let publish_url = match screen_spy_media::publish_url(
        config,
        &hub.token,
        &agent_id,
        fallback_host,
        screen_spy_common::now_ms(),
    ) {
        Ok(url) => url,
        Err(err) => {
            warn!(agent_id = %agent_id, error = %err, "could not derive a media publish URL");
            return json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "could not derive a media publish URL",
            );
        }
    };
    let command = Command::StartMedia {
        publish_url,
        fps,
        max_width,
        bitrate_kbps,
        audio,
    };
    match hub.command(&agent_id, command, COMMAND_TIMEOUT).await {
        Ok(data) => Json(serde_json::json!({"ok": true, "data": data})).into_response(),
        Err(err) => bad_gateway(err),
    }
}

/// Stop an agent's RTMP publish.
async fn stop_media(State(hub): State<Arc<Hub>>, Path(agent_id): Path<String>) -> Response {
    if !valid_media_agent_id(&agent_id) {
        return json_error(StatusCode::BAD_REQUEST, "invalid agent_id");
    }
    let Some(config) = hub.media_config() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "live media plane is not enabled",
        );
    };
    if !config.enabled {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "live media plane is not enabled",
        );
    }
    match hub
        .command(&agent_id, Command::StopMedia, COMMAND_TIMEOUT)
        .await
    {
        Ok(data) => Json(serde_json::json!({"ok": true, "data": data})).into_response(),
        Err(err) => bad_gateway(err),
    }
}

/// Serve one HLS playlist or segment. The token is in the path so a browser
/// media element can fetch it without an Authorization header. It must be the
/// signed, agent-scoped playback token for exactly this agent: the master
/// token, a publish token, and another agent's playback token are all rejected.
/// Only the packager's exact filenames are served.
async fn hls_file(
    State(hub): State<Arc<Hub>>,
    Path((agent_id, token, file)): Path<(String, String, String)>,
) -> Response {
    if !valid_media_agent_id(&agent_id) || !valid_hls_file(&file) {
        return json_error(StatusCode::BAD_REQUEST, "invalid media path");
    }
    if !verify_playback_token(&hub.token, &agent_id, &token) {
        return json_error(StatusCode::UNAUTHORIZED, "missing or invalid token");
    }
    let Some(plane) = hub.media() else {
        return json_error(StatusCode::NOT_FOUND, "live media is not available");
    };
    let Some(path) = hls_file_path(plane.hls_dir(), &agent_id, &file) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid media path");
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut response = Response::new(Body::from(bytes));
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(hls_content_type(&file)),
            );
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(hls_cache_control(&file)),
            );
            response
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            json_error(StatusCode::NOT_FOUND, "media file not found")
        }
        Err(err) => {
            warn!(path = %path.display(), error = %err, "failed to read HLS file");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to read media file",
            )
        }
    }
}

/// Shared WHEP route prelude: agent id shape, scoped playback token, plane
/// present, and WHEP enabled on it. The token is deliberately checked before
/// the plane so an unauthenticated request cannot probe whether media is up.
#[cfg(feature = "webrtc")]
async fn whep_plane(
    hub: &Hub,
    agent_id: &str,
    token: &str,
) -> Result<Arc<MediaPlane>, Box<Response>> {
    if !valid_media_agent_id(agent_id) {
        return Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "invalid media path",
        )));
    }
    if !verify_playback_token(&hub.token, agent_id, token) {
        return Err(Box::new(json_error(
            StatusCode::UNAUTHORIZED,
            "missing or invalid token",
        )));
    }
    let Some(plane) = hub.media().cloned() else {
        return Err(Box::new(json_error(
            StatusCode::NOT_FOUND,
            "live media is not available",
        )));
    };
    if !plane.webrtc_enabled() {
        return Err(Box::new(json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "webrtc live playback is not enabled",
        )));
    }
    Ok(plane)
}

/// Map a media-plane WHEP error to an HTTP response. Never echoes the SDP or
/// the token; transport details are reduced to a short message.
#[cfg(feature = "webrtc")]
fn whep_error_response(err: WhepError) -> Response {
    match err {
        WhepError::Unauthorized => json_error(StatusCode::UNAUTHORIZED, "missing or invalid token"),
        WhepError::BadOffer(_) => json_error(StatusCode::BAD_REQUEST, "invalid SDP offer"),
        WhepError::BadCandidate(_) => json_error(StatusCode::BAD_REQUEST, "invalid ICE candidate"),
        WhepError::UnknownSession => json_error(StatusCode::NOT_FOUND, "no such WHEP session"),
        WhepError::SessionLimit => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "too many active WHEP sessions",
        ),
        WhepError::Disabled => json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "webrtc live playback is not enabled",
        ),
        WhepError::Other(_) => json_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "webrtc negotiation failed",
        ),
    }
}

/// WHEP `POST`: create a session from an SDP offer.
#[cfg(feature = "webrtc")]
async fn whep_offer_handler(
    State(hub): State<Arc<Hub>>,
    Path((agent_id, token)): Path<(String, String)>,
    body: Bytes,
) -> Response {
    let plane = match whep_plane(&hub, &agent_id, &token).await {
        Ok(plane) => plane,
        Err(response) => return *response,
    };
    let Ok(offer) = std::str::from_utf8(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid SDP offer");
    };
    // The server is served without `ConnectInfo`, so the peer address is not
    // available here; arcly uses it only as a hint, not for authorization.
    match plane.whep_offer(&agent_id, &token, offer, None).await {
        Ok((session, answer)) => {
            let location = format!("/media/whep/{agent_id}/{token}/{session}");
            let mut response = Response::new(Body::from(answer));
            *response.status_mut() = StatusCode::CREATED;
            let headers = response.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/sdp"),
            );
            if let Ok(value) = HeaderValue::from_str(&location) {
                headers.insert(header::LOCATION, value);
            }
            response
        }
        Err(err) => whep_error_response(err),
    }
}

/// WHEP `PATCH`: apply a trickle-ICE candidate fragment.
#[cfg(feature = "webrtc")]
async fn whep_trickle_handler(
    State(hub): State<Arc<Hub>>,
    Path((agent_id, token, session)): Path<(String, String, String)>,
    body: Bytes,
) -> Response {
    let plane = match whep_plane(&hub, &agent_id, &token).await {
        Ok(plane) => plane,
        Err(response) => return *response,
    };
    let Ok(fragment) = std::str::from_utf8(&body) else {
        return json_error(StatusCode::BAD_REQUEST, "invalid ICE candidate");
    };
    match plane.whep_trickle(&session, fragment).await {
        Ok(added) => Json(serde_json::json!({"ok": true, "added": added})).into_response(),
        Err(err) => whep_error_response(err),
    }
}

/// WHEP `DELETE`: tear the session down and drop its transport.
#[cfg(feature = "webrtc")]
async fn whep_delete_handler(
    State(hub): State<Arc<Hub>>,
    Path((agent_id, token, session)): Path<(String, String, String)>,
) -> Response {
    let plane = match whep_plane(&hub, &agent_id, &token).await {
        Ok(plane) => plane,
        Err(response) => return *response,
    };
    if plane.whep_close(&session).await {
        Json(serde_json::json!({"ok": true})).into_response()
    } else {
        json_error(StatusCode::NOT_FOUND, "no such WHEP session")
    }
}

fn json_error(status: StatusCode, message: impl Into<String>) -> Response {
    (
        status,
        Json(serde_json::json!({"ok": false, "error": message.into()})),
    )
        .into_response()
}

async fn download_segment(
    State(hub): State<Arc<Hub>>,
    Path((agent_id, name)): Path<(String, String)>,
) -> Response {
    if !valid_segment_name(&name) {
        return (
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"ok": false, "error": "invalid segment name"})),
        )
            .into_response();
    }
    let transfer_id = hub.next_id();
    let (tx, mut rx) = mpsc::unbounded_channel();
    hub.transfers.insert(transfer_id, tx);

    let command = Command::FetchSegment {
        name: name.clone(),
        transfer_id,
    };
    if let Err(err) = hub.command(&agent_id, command, COMMAND_TIMEOUT).await {
        hub.transfers.remove(&transfer_id);
        return bad_gateway(err);
    }

    let mut data = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(120);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            hub.transfers.remove(&transfer_id);
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Json(serde_json::json!({"ok": false, "error": "segment transfer timed out"})),
            )
                .into_response();
        }
        match timeout(remaining.min(Duration::from_secs(30)), rx.recv()).await {
            Ok(Some(TransferEvent::Chunk(chunk))) => {
                if data.len() as u64 + chunk.len() as u64 > MAX_SEGMENT_BYTES {
                    hub.transfers.remove(&transfer_id);
                    return (
                        StatusCode::PAYLOAD_TOO_LARGE,
                        Json(serde_json::json!({"ok": false, "error": "segment too large"})),
                    )
                        .into_response();
                }
                data.extend_from_slice(&chunk);
            }
            Ok(Some(TransferEvent::End(None))) => break,
            Ok(Some(TransferEvent::End(Some(err)))) => {
                hub.transfers.remove(&transfer_id);
                return bad_gateway(err);
            }
            Ok(None) => {
                hub.transfers.remove(&transfer_id);
                return bad_gateway("segment transfer ended unexpectedly".to_string());
            }
            Err(_) => continue,
        }
    }
    hub.transfers.remove(&transfer_id);

    let mut response = Response::new(Body::from(data));
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("video/webm"));
    if let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\"")) {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}

fn bad_gateway(message: String) -> Response {
    (
        StatusCode::BAD_GATEWAY,
        Json(serde_json::json!({"ok": false, "error": message})),
    )
        .into_response()
}

// ---------------------------------------------------------------- agent side

async fn agent_ws(ws: WebSocketUpgrade, State(hub): State<Arc<Hub>>) -> Response {
    ws.on_upgrade(move |socket| agent_connection(socket, hub))
}

async fn agent_connection(socket: WebSocket, hub: Arc<Hub>) {
    let (mut sink, mut stream) = socket.split();

    let first = match timeout(Duration::from_secs(10), stream.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str::<AgentMsg>(&text).ok(),
        _ => None,
    };
    let Some(AgentMsg::Hello {
        agent_id,
        token,
        hostname,
        os,
        version,
        capabilities,
        display_name,
    }) = first
    else {
        warn!("agent connection did not start with a hello");
        return;
    };

    if !valid_agent_id(&agent_id) {
        let _ = sink
            .send(ws_json(&ServerMsg::Goodbye {
                reason: "invalid agent_id".into(),
            }))
            .await;
        return;
    }
    if !token_matches(&hub.token, Some(&token)) {
        warn!(agent_id = %agent_id, "agent rejected: invalid token");
        let _ = sink
            .send(ws_json(&ServerMsg::Goodbye {
                reason: "invalid token".into(),
            }))
            .await;
        let _ = sink.close().await;
        return;
    }

    let (tx, mut rx) = mpsc::channel::<ServerMsg>(256);
    let (live_tx, _) = broadcast::channel::<Vec<u8>>(128);
    let conn_id = hub.next_id();
    let status = AgentStatus {
        agent_id: agent_id.clone(),
        hostname: hostname.clone(),
        os: os.clone(),
        version: version.clone(),
        ..Default::default()
    };
    let handle = Arc::new(AgentHandle {
        id: agent_id.clone(),
        conn_id,
        hostname,
        os,
        version,
        display_name,
        capabilities,
        tx,
        pending: Mutex::new(HashMap::new()),
        live_tx,
        status: Mutex::new(status),
        connected_at: Instant::now(),
        last_seen: Mutex::new(Instant::now()),
        watchers: AtomicUsize::new(0),
        shutdown: CancellationToken::new(),
    });

    if let Some(old) = hub.agents.insert(agent_id.clone(), Arc::clone(&handle)) {
        old.shutdown.cancel();
        let _ = old.tx.try_send(ServerMsg::Goodbye {
            reason: "superseded by a new connection".into(),
        });
    }
    info!(agent_id = %agent_id, hostname = %handle.hostname, "agent connected");
    hub.broadcast_agents();

    let welcome = ServerMsg::Welcome {
        server_time_ms: screen_spy_common::now_ms(),
        version: VERSION.to_string(),
    };
    if sink.send(ws_json(&welcome)).await.is_err() {
        cleanup_agent(&hub, &handle, conn_id).await;
        return;
    }

    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if sink.send(ws_json(&message)).await.is_err() {
                break;
            }
        }
    });

    loop {
        tokio::select! {
            _ = handle.shutdown.cancelled() => break,
            incoming = stream.next() => {
                let Some(Ok(message)) = incoming else { break };
                handle.touch();
                match message {
                    Message::Text(text) => match serde_json::from_str::<AgentMsg>(&text) {
                        Ok(message) => hub.handle_agent_message(&handle, message),
                        Err(err) => warn!(agent_id = %handle.id, error = %err, "unparseable agent message"),
                    },
                    Message::Binary(data) => handle_agent_binary(&hub, &handle, &data),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        }
    }

    cleanup_agent(&hub, &handle, conn_id).await;
    drop(handle);
    let _ = timeout(Duration::from_secs(2), writer).await;
    info!(agent_id = %agent_id, "agent disconnected");
}

async fn cleanup_agent(hub: &Arc<Hub>, handle: &Arc<AgentHandle>, conn_id: u64) {
    handle.shutdown.cancel();
    hub.agents
        .remove_if(&handle.id, |_, value| value.conn_id == conn_id);
    hub.broadcast_agents();
    handle.pending.lock().unwrap().clear();
}

fn handle_agent_binary(hub: &Arc<Hub>, handle: &Arc<AgentHandle>, data: &[u8]) {
    match data.first().copied() {
        Some(FRAME_LIVE_VIDEO) | Some(FRAME_LIVE_AUDIO) => {
            let _ = handle.live_tx.send(data.to_vec());
        }
        Some(FRAME_FILE_CHUNK) => {
            if let Some(FileFrame::Chunk(chunk)) = parse_file_frame(data) {
                if let Some(sender) = hub.transfers.get(&chunk.transfer_id) {
                    let _ = sender.send(TransferEvent::Chunk(chunk.data.to_vec()));
                }
            }
        }
        Some(FRAME_FILE_END) => {
            if let Some(FileFrame::End(end)) = parse_file_frame(data) {
                if let Some((_, sender)) = hub.transfers.remove(&end.transfer_id) {
                    let _ = sender.send(TransferEvent::End(if end.error {
                        Some("agent failed to read the segment".to_string())
                    } else {
                        None
                    }));
                }
            }
        }
        _ => {}
    }
}

fn valid_agent_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn ws_json<T: serde::Serialize>(message: &T) -> Message {
    Message::Text(serde_json::to_string(message).unwrap_or_default().into())
}

// ------------------------------------------------------------------- ui side

async fn ui_ws(
    ws: WebSocketUpgrade,
    State(hub): State<Arc<Hub>>,
    Query(params): Query<HashMap<String, String>>,
) -> Response {
    if !token_matches(&hub.token, params.get("token").map(String::as_str)) {
        return (
            StatusCode::UNAUTHORIZED,
            "missing or invalid token (append ?token=...)",
        )
            .into_response();
    }
    ws.on_upgrade(move |socket| ui_connection(socket, hub))
}

async fn ui_connection(socket: WebSocket, hub: Arc<Hub>) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Outgoing>(512);
    let writer = tokio::spawn(async move {
        while let Some(message) = out_rx.recv().await {
            let wire = match message {
                Outgoing::Text(text) => Message::Text(text.into()),
                Outgoing::Binary(data) => Message::Binary(data.into()),
            };
            if sink.send(wire).await.is_err() {
                break;
            }
        }
    });

    let mut ui_events = hub.ui_tx.subscribe();
    let _ = send_event(
        &out_tx,
        &UiEvent::Hello {
            version: VERSION.to_string(),
        },
    )
    .await;
    let _ = send_event(
        &out_tx,
        &UiEvent::Agents {
            agents: hub.summaries(),
        },
    )
    .await;

    let mut active: Option<ActiveWatch> = None;

    loop {
        tokio::select! {
            incoming = stream.next() => {
                let Some(Ok(message)) = incoming else { break };
                match message {
                    Message::Text(text) => match serde_json::from_str::<UiMsg>(&text) {
                        Ok(message) => handle_ui_message(&hub, &out_tx, &mut active, message).await,
                        Err(err) => {
                            let _ = send_event(&out_tx, &UiEvent::Error {
                                message: format!("bad UI message: {err}"),
                            }).await;
                        }
                    },
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            event = ui_events.recv() => {
                match event {
                    Ok(event) => {
                        if out_tx.send(Outgoing::Text(serde_json::to_string(&event).unwrap_or_default())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let _ = send_event(&out_tx, &UiEvent::Agents { agents: hub.summaries() }).await;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }

    stop_watch(&hub, &mut active).await;
    drop(out_tx);
    let _ = timeout(Duration::from_secs(2), writer).await;
}

async fn handle_ui_message(
    hub: &Arc<Hub>,
    out: &mpsc::Sender<Outgoing>,
    active: &mut Option<ActiveWatch>,
    message: UiMsg,
) {
    match message {
        UiMsg::Watch { agent_id } => {
            stop_watch(hub, active).await;
            match hub.watch(&agent_id).await {
                Ok(receiver) => {
                    *active = Some(spawn_forwarder(receiver, out.clone(), agent_id.clone()));
                    let _ = send_event(out, &UiEvent::WatchOk { agent_id }).await;
                }
                Err(err) => {
                    let _ = send_event(out, &UiEvent::Error { message: err }).await;
                }
            }
        }
        UiMsg::Unwatch => stop_watch(hub, active).await,
        UiMsg::Command {
            agent_id,
            request_id,
            command,
        } => {
            let outcome = hub.command(&agent_id, command, COMMAND_TIMEOUT).await;
            let event = match outcome {
                Ok(data) => UiEvent::CommandResult {
                    agent_id,
                    request_id,
                    ok: true,
                    error: None,
                    data,
                },
                Err(err) => UiEvent::CommandResult {
                    agent_id,
                    request_id,
                    ok: false,
                    error: Some(err),
                    data: None,
                },
            };
            let _ = send_event(out, &event).await;
        }
        UiMsg::Ping => {
            let _ = send_event(out, &UiEvent::Pong).await;
        }
    }
}

async fn send_event(tx: &mpsc::Sender<Outgoing>, event: &UiEvent) -> Result<(), ()> {
    let text = serde_json::to_string(event).map_err(|_| ())?;
    tx.send(Outgoing::Text(text)).await.map_err(|_| ())
}

fn spawn_forwarder(
    mut receiver: broadcast::Receiver<Vec<u8>>,
    out: mpsc::Sender<Outgoing>,
    agent_id: String,
) -> ActiveWatch {
    let cancel = CancellationToken::new();
    let token = cancel.clone();
    let task_agent = agent_id.clone();
    let task = tokio::spawn(async move {
        let agent_id = task_agent;
        loop {
            tokio::select! {
                _ = token.cancelled() => break,
                packet = receiver.recv() => match packet {
                    Ok(frame) => {
                        if out.send(Outgoing::Binary(frame)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(dropped)) => {
                        debug!(dropped, %agent_id, "live frames lagged behind");
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        let event = UiEvent::Error {
                            message: format!("agent {agent_id} disconnected; live view stopped"),
                        };
                        let _ = send_event(&out, &event).await;
                        break;
                    }
                }
            }
        }
    });
    ActiveWatch {
        agent_id,
        cancel,
        task,
    }
}

async fn stop_watch(hub: &Arc<Hub>, active: &mut Option<ActiveWatch>) {
    let Some(watch) = active.take() else {
        return;
    };
    watch.cancel.cancel();
    watch.task.abort();
    hub.unwatch(&watch.agent_id).await;
}
