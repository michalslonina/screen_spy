//! Route-level tests for the media endpoints. These never start the media
//! engine, so they bind only an ephemeral HTTP port and need no broker.
//!
//! Pure URL/path/auth/media-info cases live in `screen-spy-media`; this module
//! pins how the server handles a disabled plane and a bad token or path.

use std::net::SocketAddr;
use std::sync::Arc;

use futures_util::{SinkExt, StreamExt};
use screen_spy_media::{mint_playback_token, mint_publish_token, MediaConfig};
use screen_spy_proto::{AgentMsg, Capabilities, Command, ServerMsg, VERSION};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;

use crate::{build_router, Hub};

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

async fn start_server(token: &str) -> SocketAddr {
    let hub = Arc::new(Hub::new(token.to_string()));
    let app = build_router(hub);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    addr
}

async fn get(addr: SocketAddr, path: &str) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let request = format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let split = buf
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..split]);
    let code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (code, buf[split..].to_vec())
}

async fn start_server_with_hub(token: &str) -> (SocketAddr, Arc<Hub>) {
    let hub = Arc::new(Hub::new(token.to_string()));
    let app = build_router(hub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, hub)
}

async fn post(addr: SocketAddr, path: &str, body: Option<&str>) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let body = body.unwrap_or("");
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let split = buf
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|i| i + 4)
        .unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..split]);
    let code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (code, buf[split..].to_vec())
}

/// Enabled media configuration that never binds anything (route tests only
/// exercise command plumbing; no engine or ffmpeg runs in the default suite).
fn enabled_media_config() -> MediaConfig {
    MediaConfig {
        enabled: true,
        rtmp_bind: "0.0.0.0:1935".into(),
        ..MediaConfig::default()
    }
}

#[cfg_attr(test, test)]
fn media_info_requires_auth_and_reports_a_disabled_plane() {
    block_on(media_info_requires_auth_and_reports_a_disabled_plane_async());
}

async fn media_info_requires_auth_and_reports_a_disabled_plane_async() {
    let addr = start_server("secret").await;

    let (code, _) = get(addr, "/api/agents/cam/media").await;
    assert_eq!(code, 401, "media info must require the server token");

    let (code, _) = get(addr, "/api/agents/cam/media?token=wrong").await;
    assert_eq!(code, 401);

    let (code, body) = get(addr, "/api/agents/cam/media?token=secret").await;
    assert_eq!(code, 503, "disabled plane should be unavailable");
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(value["ok"], false);
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("not enabled"),
        "unexpected error: {value}"
    );

    // A leading-dot id is rejected before the plane is read.
    let (code, _) = get(addr, "/api/agents/.hidden/media?token=secret").await;
    assert_eq!(code, 400, "invalid agent id must not return media info");
}

#[cfg_attr(test, test)]
fn media_start_and_stop_require_auth_and_report_disabled_plane() {
    block_on(media_start_and_stop_require_auth_and_report_disabled_plane_async());
}

async fn media_start_and_stop_require_auth_and_report_disabled_plane_async() {
    let (addr, hub) = start_server_with_hub("secret").await;

    // Auth comes before everything else.
    let (code, _) = post(addr, "/api/agents/cam/media/start", None).await;
    assert_eq!(code, 401);
    let (code, _) = post(addr, "/api/agents/cam/media/start?token=wrong", Some("{}")).await;
    assert_eq!(code, 401);
    let (code, _) = post(addr, "/api/agents/cam/media/stop", None).await;
    assert_eq!(code, 401);

    // No media configuration at all: the plane is unavailable.
    let (code, body) = post(addr, "/api/agents/cam/media/start?token=secret", None).await;
    assert_eq!(code, 503);
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(value["error"]
        .as_str()
        .unwrap_or_default()
        .contains("not enabled"));

    // Invalid ids and bodies are rejected before the plane is consulted.
    let (code, _) = post(
        addr,
        "/api/agents/.hidden/media/start?token=secret",
        Some("{}"),
    )
    .await;
    assert_eq!(code, 400);
    let (code, _) = post(
        addr,
        "/api/agents/cam/media/start?token=secret",
        Some("{not json"),
    )
    .await;
    assert_eq!(code, 400);

    // An explicitly disabled configuration still reports 503.
    assert!(hub.set_media_config(MediaConfig::default()));
    let (code, _) = post(addr, "/api/agents/cam/media/start?token=secret", None).await;
    assert_eq!(code, 503);
    let (code, _) = post(addr, "/api/agents/cam/media/stop?token=secret", None).await;
    assert_eq!(code, 503);
}

#[cfg_attr(test, test)]
fn media_start_for_an_offline_agent_is_bad_gateway() {
    block_on(media_start_for_an_offline_agent_is_bad_gateway_async());
}

async fn media_start_for_an_offline_agent_is_bad_gateway_async() {
    let (addr, hub) = start_server_with_hub("secret").await;
    assert!(hub.set_media_config(enabled_media_config()));

    let (code, body) = post(
        addr,
        "/api/agents/ghost/media/start?token=secret",
        Some(r#"{"fps":10}"#),
    )
    .await;
    assert_eq!(code, 502, "{}", String::from_utf8_lossy(&body));
    let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(
        value["error"]
            .as_str()
            .unwrap_or_default()
            .contains("offline"),
        "unexpected error: {value}"
    );
}

#[cfg_attr(test, test)]
fn media_start_sends_a_minted_url_and_no_token_in_the_response() {
    block_on(media_start_sends_a_minted_url_and_no_token_in_the_response_async());
}

async fn media_start_sends_a_minted_url_and_no_token_in_the_response_async() {
    let (addr, hub) = start_server_with_hub("secret").await;
    let mut config = enabled_media_config();
    config.public_rtmp_url = None;
    assert!(hub.set_media_config(config));

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
        .await
        .unwrap();
    send_json(
        &mut ws,
        &AgentMsg::Hello {
            agent_id: "cam".into(),
            token: "secret".into(),
            hostname: "cam-host".into(),
            os: "test".into(),
            version: VERSION.into(),
            capabilities: Capabilities {
                media: true,
                ..Default::default()
            },
            display_name: None,
        },
    )
    .await;
    assert!(matches!(
        next_server(&mut ws).await,
        Some(ServerMsg::Welcome { .. })
    ));

    let post_task = tokio::spawn(async move {
        post(
            addr,
            "/api/agents/cam/media/start?token=secret",
            Some(r#"{"fps":10,"max_width":640,"bitrate_kbps":800,"audio":true}"#),
        )
        .await
    });

    let (id, command) = match next_server(&mut ws).await {
        Some(ServerMsg::Command { id, command }) => (id, command),
        other => panic!("expected StartMedia, got {other:?}"),
    };
    match &command {
        Command::StartMedia {
            publish_url,
            fps,
            max_width,
            bitrate_kbps,
            audio,
        } => {
            // The Host header is the test server's 127.0.0.1:<port>; the RTMP
            // port comes from rtmp_bind.
            assert!(
                publish_url.starts_with("rtmp://127.0.0.1:1935/live/cam?token="),
                "unexpected publish URL: {publish_url}"
            );
            assert!(!publish_url.contains("not-the-token"));
            assert_eq!(*fps, 10.0);
            assert_eq!(*max_width, 640);
            assert_eq!(*bitrate_kbps, 800);
            assert!(*audio);
        }
        other => panic!("expected StartMedia, got {other:?}"),
    }
    send_json(
        &mut ws,
        &AgentMsg::Response {
            id,
            ok: true,
            error: None,
            data: Some(serde_json::json!({"media": {"active": true}})),
        },
    )
    .await;

    let (code, body) = post_task.await.unwrap();
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
    let text = String::from_utf8_lossy(&body);
    assert!(!text.contains("token="), "response leaked a publish token");

    // Stop reaches the same agent.
    let post_task =
        tokio::spawn(
            async move { post(addr, "/api/agents/cam/media/stop?token=secret", None).await },
        );
    let (id, command) = match next_server(&mut ws).await {
        Some(ServerMsg::Command { id, command }) => (id, command),
        other => panic!("expected StopMedia, got {other:?}"),
    };
    assert_eq!(command, Command::StopMedia);
    send_json(
        &mut ws,
        &AgentMsg::Response {
            id,
            ok: true,
            error: None,
            data: Some(serde_json::json!({"media": {"active": false}})),
        },
    )
    .await;
    let (code, _) = post_task.await.unwrap();
    assert_eq!(code, 200);
}

async fn send_json<T: serde::Serialize>(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    value: &T,
) {
    ws.send(Message::Text(serde_json::to_string(value).unwrap().into()))
        .await
        .unwrap();
}

async fn next_server(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Option<ServerMsg> {
    match tokio::time::timeout(std::time::Duration::from_secs(5), ws.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

#[cfg_attr(test, test)]
fn hls_route_enforces_token_and_strict_filenames() {
    block_on(hls_route_enforces_token_and_strict_filenames_async());
}

async fn hls_route_enforces_token_and_strict_filenames_async() {
    let addr = start_server("secret").await;
    let playback = mint_playback_token("secret", "cam", 0, 0);
    let publish = mint_publish_token("secret", "cam", 9_999_999_999);
    let other = mint_playback_token("secret", "other", 0, 0);

    // An empty token segment never reaches the handler (the route does not
    // match), so it must not serve either.
    let (code, _) = get(addr, "/media/hls/cam//index.m3u8").await;
    assert!(
        code == 401 || code == 404,
        "empty token must be rejected, got {code}"
    );

    // The master token, a publish token, another agent's playback token, and a
    // random wrong token are all rejected.
    for token in ["secret", &publish, &other, "wrong"] {
        let (code, _) = get(addr, &format!("/media/hls/cam/{token}/index.m3u8")).await;
        assert_eq!(code, 401, "token {token:?} must be rejected");
    }

    // The correct agent's playback token passes auth; with no media plane the
    // file simply does not exist.
    let (code, _) = get(addr, &format!("/media/hls/cam/{playback}/index.m3u8")).await;
    assert_eq!(code, 404);

    // Leading-dot agent id is never a legal path component.
    let (code, _) = get(addr, &format!("/media/hls/.hidden/{playback}/index.m3u8")).await;
    assert_eq!(code, 400);

    // Encoded traversal in the filename is rejected, not resolved.
    let (code, _) = get(
        addr,
        &format!("/media/hls/cam/{playback}/..%2Fetc%2Fpasswd"),
    )
    .await;
    assert_eq!(code, 400);

    // Only the packager's exact names are served.
    let (code, _) = get(addr, &format!("/media/hls/cam/{playback}/init.mp4")).await;
    assert_eq!(code, 400);

    // A viewer token is not a control-plane credential: this agent's playback
    // token must not authenticate the admin API, and neither may another
    // agent's.
    for path in [
        format!("/api/agents?token={playback}"),
        format!("/api/agents/cam/media?token={playback}"),
        format!("/api/agents/cam/snapshot?token={other}"),
    ] {
        let (code, _) = get(addr, &path).await;
        assert_eq!(code, 401, "playback token must not authenticate {path}");
    }
    let (code, _) = get(addr, "/api/agents?token=secret").await;
    assert_eq!(code, 200, "the master token must still authenticate /api");
}

#[cfg(feature = "test-support")]
pub(crate) fn cases() -> Vec<(&'static str, fn())> {
    vec![
        (
            "media_info_requires_auth_and_reports_a_disabled_plane",
            media_info_requires_auth_and_reports_a_disabled_plane,
        ),
        (
            "media_start_and_stop_require_auth_and_report_disabled_plane",
            media_start_and_stop_require_auth_and_report_disabled_plane,
        ),
        (
            "media_start_for_an_offline_agent_is_bad_gateway",
            media_start_for_an_offline_agent_is_bad_gateway,
        ),
        (
            "media_start_sends_a_minted_url_and_no_token_in_the_response",
            media_start_sends_a_minted_url_and_no_token_in_the_response,
        ),
        (
            "hls_route_enforces_token_and_strict_filenames",
            hls_route_enforces_token_and_strict_filenames,
        ),
    ]
}
