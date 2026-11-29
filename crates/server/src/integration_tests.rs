//! Server integration tests, compiled into the single `screen-spy-tests`
//! executable via the `test-support` feature.
//!
//! Each test has a synchronous wrapper (which is what the combined runner
//! calls, and what libtest discovers under `cargo test`) and an async body
//! that runs on its own Tokio runtime.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use screen_spy_proto::{
    file_chunk_frame, file_end_frame, live_frame, AgentMsg, AgentStatus, Capabilities, Command,
    ServerMsg, UiEvent, UiMsg, FRAME_LIVE_VIDEO, VERSION,
};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use crate::{build_router, Hub};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

async fn start_server(token: &str) -> (SocketAddr, Arc<Hub>) {
    let hub = Arc::new(Hub::new(token.to_string()));
    let app = build_router(hub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, hub)
}

async fn next_msg(ws: &mut Ws) -> Option<Message> {
    match tokio::time::timeout(Duration::from_secs(5), ws.next()).await {
        Ok(Some(Ok(message))) => Some(message),
        _ => None,
    }
}

async fn next_server(ws: &mut Ws) -> Option<ServerMsg> {
    match next_msg(ws).await {
        Some(Message::Text(text)) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

async fn next_ui(ws: &mut Ws) -> Option<UiEvent> {
    match next_msg(ws).await {
        Some(Message::Text(text)) => serde_json::from_str(&text).ok(),
        _ => None,
    }
}

fn hello(agent_id: &str, token: &str) -> AgentMsg {
    hello_full(agent_id, agent_id, token, None)
}

/// Build a hello with explicit hostname/display name. `None` for the display
/// name omits the field on the wire, exactly like an older agent.
fn hello_full(agent_id: &str, hostname: &str, token: &str, display_name: Option<&str>) -> AgentMsg {
    AgentMsg::Hello {
        agent_id: agent_id.to_string(),
        token: token.to_string(),
        hostname: hostname.to_string(),
        os: "test".to_string(),
        version: VERSION.to_string(),
        capabilities: Capabilities {
            live_video: true,
            live_audio: true,
            audio_capture: false,
            synthetic: true,
            media: false,
        },
        display_name: display_name.map(str::to_string),
    }
}

fn status(agent_id: &str) -> AgentMsg {
    AgentMsg::Status {
        status: AgentStatus {
            agent_id: agent_id.to_string(),
            hostname: agent_id.to_string(),
            os: "test".to_string(),
            version: VERSION.to_string(),
            capture_fps: 1.0,
            ..Default::default()
        },
    }
}

async fn send_json<T: serde::Serialize>(ws: &mut Ws, value: &T) {
    ws.send(Message::Text(serde_json::to_string(value).unwrap().into()))
        .await
        .unwrap();
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, Vec<u8>) {
    let (code, _head, body) = http_full(addr, method, path, token, body).await;
    (code, body)
}

/// Like [`http`] but also returns the response head (status line + headers).
async fn http_full(
    addr: SocketAddr,
    method: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&str>,
) -> (u16, String, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    if let Some(body) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    if let Some(body) = body {
        request.push_str(body);
    }
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    stream.read_to_end(&mut buf).await.unwrap();
    let split = find(&buf, b"\r\n\r\n").map(|i| i + 4).unwrap_or(buf.len());
    let head = String::from_utf8_lossy(&buf[..split]).to_string();
    let code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    (code, head, buf[split..].to_vec())
}

async fn wait_for_agents(hub: &Arc<Hub>, ids: &[&str]) {
    for _ in 0..100 {
        if ids.iter().all(|id| hub.agents.contains_key(*id)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let present: Vec<String> = hub.agents.iter().map(|entry| entry.key().clone()).collect();
    panic!("agents {ids:?} never registered; present: {present:?}");
}

fn parse<T: DeserializeOwned>(body: &[u8]) -> T {
    serde_json::from_slice(body).unwrap()
}

#[cfg_attr(test, test)]
fn health_is_open_and_api_requires_token() {
    block_on(health_is_open_and_api_requires_token_async());
}

async fn health_is_open_and_api_requires_token_async() {
    let (addr, _hub) = start_server("secret").await;

    let (code, body) = http(addr, "GET", "/health", None, None).await;
    assert_eq!(code, 200);
    let value: serde_json::Value = parse(&body);
    assert_eq!(value["ok"], true);

    let (code, _) = http(addr, "GET", "/api/agents", None, None).await;
    assert_eq!(code, 401);

    let (code, _) = http(addr, "GET", "/api/agents?token=wrong", None, None).await;
    assert_eq!(code, 401);

    let (code, body) = http(addr, "GET", "/api/agents", Some("secret"), None).await;
    assert_eq!(code, 200);
    let agents: Vec<serde_json::Value> = parse(&body);
    assert!(agents.is_empty());
}

#[cfg_attr(test, test)]
fn agent_with_bad_token_is_rejected() {
    block_on(agent_with_bad_token_is_rejected_async());
}

async fn agent_with_bad_token_is_rejected_async() {
    let (addr, _hub) = start_server("secret").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
        .await
        .unwrap();
    send_json(&mut ws, &hello("kid-pc", "wrong")).await;

    match next_server(&mut ws).await {
        Some(ServerMsg::Goodbye { reason }) => assert!(reason.contains("token")),
        other => panic!("expected goodbye, got {other:?}"),
    }
}

#[cfg_attr(test, test)]
fn ui_with_bad_token_is_rejected() {
    block_on(ui_with_bad_token_is_rejected_async());
}

async fn ui_with_bad_token_is_rejected_async() {
    let (addr, _hub) = start_server("secret").await;
    let result = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token=wrong")).await;
    assert!(result.is_err(), "UI websocket should reject a bad token");
}

#[cfg_attr(test, test)]
fn command_to_unknown_agent_errors() {
    block_on(command_to_unknown_agent_errors_async());
}

async fn command_to_unknown_agent_errors_async() {
    let hub = Hub::new("secret".into());
    let err = hub
        .command("ghost", Command::Status, Duration::from_millis(50))
        .await
        .unwrap_err();
    assert!(err.contains("offline"), "unexpected error: {err}");
}

#[cfg_attr(test, test)]
fn full_roundtrip_watch_live_download() {
    block_on(full_roundtrip_watch_live_download_async());
}

async fn full_roundtrip_watch_live_download_async() {
    let (addr, _hub) = start_server("secret").await;

    // A scripted agent: answers every command, streams one live frame after
    // StartLive, and serves one segment.
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let agent = tokio::spawn(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
            .await
            .unwrap();
        send_json(&mut ws, &hello("test-agent", "secret")).await;
        match next_server(&mut ws).await {
            Some(ServerMsg::Welcome { .. }) => {}
            other => panic!("expected welcome, got {other:?}"),
        }
        send_json(&mut ws, &status("test-agent")).await;

        loop {
            let message = match next_msg(&mut ws).await {
                Some(Message::Text(text)) => serde_json::from_str::<ServerMsg>(&text).unwrap(),
                Some(Message::Close(_)) | None => break,
                Some(_) => continue,
            };
            match message {
                ServerMsg::Command { id, command } => {
                    let _ = cmd_tx.send(command.clone());
                    let fetch = match &command {
                        Command::FetchSegment { transfer_id, .. } => Some(*transfer_id),
                        _ => None,
                    };
                    send_json(
                        &mut ws,
                        &AgentMsg::Response {
                            id,
                            ok: true,
                            error: None,
                            data: Some(serde_json::json!({"ok": true})),
                        },
                    )
                    .await;
                    if matches!(command, Command::StartLive { .. }) {
                        let frame = live_frame(FRAME_LIVE_VIDEO, 4242, b"fakejpeg");
                        ws.send(Message::Binary(frame.into())).await.unwrap();
                    }
                    if let Some(transfer_id) = fetch {
                        let chunk = file_chunk_frame(transfer_id, 0, b"webm-bytes");
                        ws.send(Message::Binary(chunk.into())).await.unwrap();
                        let end = file_end_frame(transfer_id, false);
                        ws.send(Message::Binary(end.into())).await.unwrap();
                    }
                }
                ServerMsg::Goodbye { .. } => break,
                _ => {}
            }
        }
    });

    // Register through the UI and confirm the agent is visible over REST.
    let (mut ui, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/ws?token=secret"))
        .await
        .unwrap();
    assert!(matches!(
        next_ui(&mut ui).await,
        Some(UiEvent::Hello { .. })
    ));

    // The agent connects concurrently, so wait for both its registration and
    // its first status heartbeat.
    let mut registered = false;
    let mut have_status = false;
    for _ in 0..30 {
        match next_ui(&mut ui).await {
            Some(UiEvent::Agents { agents }) if agents.len() == 1 => {
                assert_eq!(agents[0].agent_id, "test-agent");
                registered = true;
                if agents[0].status.capture_fps == 1.0 {
                    have_status = true;
                    break;
                }
            }
            Some(_) => {}
            None => break,
        }
    }
    assert!(registered, "agent never appeared in the UI");
    assert!(have_status, "agent status never arrived");

    let (code, body) = http(addr, "GET", "/api/agents", Some("secret"), None).await;
    assert_eq!(code, 200);
    let agents: Vec<serde_json::Value> = parse(&body);
    assert_eq!(agents[0]["agent_id"], "test-agent");

    // Watching triggers StartLive and forwards the agent's binary frame.
    send_json(
        &mut ui,
        &UiMsg::Watch {
            agent_id: "test-agent".into(),
        },
    )
    .await;
    match cmd_rx.recv().await {
        Some(Command::StartLive { .. }) => {}
        other => panic!("expected StartLive, got {other:?}"),
    }

    let mut got_watch_ok = false;
    let mut got_frame = false;
    for _ in 0..12 {
        match next_msg(&mut ui).await {
            Some(Message::Text(text)) => {
                if let Ok(UiEvent::WatchOk { agent_id }) = serde_json::from_str::<UiEvent>(&text) {
                    assert_eq!(agent_id, "test-agent");
                    got_watch_ok = true;
                }
            }
            Some(Message::Binary(frame)) => {
                assert_eq!(
                    &frame[..],
                    &live_frame(FRAME_LIVE_VIDEO, 4242, b"fakejpeg")[..]
                );
                got_frame = true;
            }
            _ => {}
        }
        if got_watch_ok && got_frame {
            break;
        }
    }
    assert!(got_watch_ok, "did not receive WatchOk");
    assert!(got_frame, "did not receive a forwarded live frame");

    // Segment download issues FetchSegment and returns the assembled bytes.
    let (code, body) = http(
        addr,
        "GET",
        "/api/agents/test-agent/segments/20260101-000000.webm?token=secret",
        None,
        None,
    )
    .await;
    assert_eq!(
        code,
        200,
        "download failed: {}",
        String::from_utf8_lossy(&body)
    );
    assert_eq!(body, b"webm-bytes");
    match cmd_rx.recv().await {
        Some(Command::FetchSegment { name, .. }) => assert_eq!(name, "20260101-000000.webm"),
        other => panic!("expected FetchSegment, got {other:?}"),
    }

    // Unwatching releases the agent's live stream.
    send_json(&mut ui, &UiMsg::Unwatch).await;
    match cmd_rx.recv().await {
        Some(Command::StopLive) => {}
        other => panic!("expected StopLive, got {other:?}"),
    }

    agent.abort();
}

#[cfg_attr(test, test)]
fn command_post_reaches_agent() {
    block_on(command_post_reaches_agent_async());
}

async fn command_post_reaches_agent_async() {
    let (addr, _hub) = start_server("secret").await;
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
        .await
        .unwrap();
    send_json(&mut ws, &hello("post-agent", "secret")).await;
    assert!(matches!(
        next_server(&mut ws).await,
        Some(ServerMsg::Welcome { .. })
    ));

    let reply = tokio::spawn(async move {
        if let Some(ServerMsg::Command { id, command }) = next_server(&mut ws).await {
            assert_eq!(command, Command::StopLive);
            send_json(
                &mut ws,
                &AgentMsg::Response {
                    id,
                    ok: true,
                    error: None,
                    data: Some(serde_json::json!({"stopped": true})),
                },
            )
            .await;
            ws
        } else {
            panic!("expected a command");
        }
    });

    let (code, body) = http(
        addr,
        "POST",
        "/api/agents/post-agent/command?token=secret",
        None,
        Some(r#"{"action":"stop_live"}"#),
    )
    .await;
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
    let value: serde_json::Value = parse(&body);
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["stopped"], true);

    let _ws = reply.await.unwrap();
}

#[cfg_attr(test, test)]
fn display_name_is_reported_and_falls_back() {
    block_on(display_name_is_reported_and_falls_back_async());
}

async fn display_name_is_reported_and_falls_back_async() {
    let (addr, hub) = start_server("secret").await;

    // Old agent: the display_name field is omitted entirely.
    let old_agent = tokio::spawn(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
            .await
            .unwrap();
        send_json(&mut ws, &hello_full("kid-pc", "kid-host", "secret", None)).await;
        while let Some(message) = next_msg(&mut ws).await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    });

    // New agent: distinct agent_id and friendly display_name.
    let named_agent = tokio::spawn(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
            .await
            .unwrap();
        send_json(
            &mut ws,
            &hello_full("weronika-t570", "weronika-t570", "secret", Some("Weronika")),
        )
        .await;
        while let Some(message) = next_msg(&mut ws).await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    });

    wait_for_agents(&hub, &["kid-pc", "weronika-t570"]).await;

    let (code, body) = http(addr, "GET", "/api/agents", Some("secret"), None).await;
    assert_eq!(code, 200);
    let agents: Vec<serde_json::Value> = parse(&body);

    let old = agents
        .iter()
        .find(|agent| agent["agent_id"] == "kid-pc")
        .expect("old agent missing");
    assert_eq!(old["display_name"], "kid-host");

    let named = agents
        .iter()
        .find(|agent| agent["agent_id"] == "weronika-t570")
        .expect("named agent missing");
    assert_eq!(named["display_name"], "Weronika");

    old_agent.abort();
    named_agent.abort();
}

#[cfg_attr(test, test)]
fn snapshot_endpoint_returns_jpeg_bytes() {
    block_on(snapshot_endpoint_returns_jpeg_bytes_async());
}

async fn snapshot_endpoint_returns_jpeg_bytes_async() {
    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;

    let (addr, hub) = start_server("secret").await;
    let jpeg = vec![0xFFu8, 0xD8, 0xFF, 0xE0, 0x01, 0x02, 0x03, 0xFF, 0xD9];
    let encoded = STANDARD.encode(&jpeg);

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<Command>();
    let agent_encoded = encoded.clone();
    let agent = tokio::spawn(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
            .await
            .unwrap();
        send_json(&mut ws, &hello("snap-agent", "secret")).await;
        assert!(matches!(
            next_server(&mut ws).await,
            Some(ServerMsg::Welcome { .. })
        ));
        loop {
            match next_server(&mut ws).await {
                Some(ServerMsg::Command { id, command }) => {
                    let _ = cmd_tx.send(command.clone());
                    send_json(
                        &mut ws,
                        &AgentMsg::Response {
                            id,
                            ok: true,
                            error: None,
                            data: Some(serde_json::json!({
                                "jpeg_base64": agent_encoded,
                                "ts_ms": 1234u64,
                                "width": 1280u32,
                                "height": 720u32,
                            })),
                        },
                    )
                    .await;
                }
                Some(ServerMsg::Goodbye { .. }) | None => break,
                _ => {}
            }
        }
    });

    wait_for_agents(&hub, &["snap-agent"]).await;

    let playback = screen_spy_media::mint_playback_token("secret", "snap-agent", 0, 0);
    let publish = screen_spy_media::mint_publish_token("secret", "snap-agent", 9_999_999_999);
    let other = screen_spy_media::mint_playback_token("secret", "other", 0, 0);

    // Unauthenticated requests never reach the agent.
    let (code, _) = http(addr, "GET", "/api/agents/snap-agent/snapshot", None, None).await;
    assert_eq!(code, 401);
    assert!(cmd_rx.try_recv().is_err());

    // The master token, a publish token, and another agent's playback token in
    // the viewer-facing `?token=` position are all rejected.
    for token in ["secret", &publish, &other, "wrong"] {
        let (code, _) = http(
            addr,
            "GET",
            &format!("/api/agents/snap-agent/snapshot?token={token}"),
            None,
            None,
        )
        .await;
        assert_eq!(code, 401, "token {token:?} must be rejected");
        assert!(cmd_rx.try_recv().is_err());
    }

    // The admin path (Authorization: Bearer <master>) still works, with explicit
    // parameters reaching the agent; the response is raw JPEG bytes.
    let (code, head, body) = http_full(
        addr,
        "GET",
        "/api/agents/snap-agent/snapshot?max_width=1024&quality=70",
        Some("secret"),
        None,
    )
    .await;
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
    let head = head.to_ascii_lowercase();
    assert!(head.contains("content-type: image/jpeg"), "{head}");
    assert!(head.contains("cache-control: no-store"), "{head}");
    assert_eq!(body, jpeg);
    match cmd_rx.recv().await {
        Some(Command::Screenshot { max_width, quality }) => {
            assert_eq!(max_width, Some(1024));
            assert_eq!(quality, Some(70));
        }
        other => panic!("expected Screenshot, got {other:?}"),
    }

    // The viewer-facing `?token=<playback>` path works too, and missing or
    // unparsable parameters fall back to agent defaults.
    for query in [
        format!("/api/agents/snap-agent/snapshot?token={playback}"),
        format!("/api/agents/snap-agent/snapshot?token={playback}&max_width=abc&quality=999"),
    ] {
        let (code, _) = http(addr, "GET", &query, None, None).await;
        assert_eq!(code, 200, "snapshot request failed for {query}");
        match cmd_rx.recv().await {
            Some(Command::Screenshot { max_width, quality }) => {
                assert_eq!(max_width, None);
                assert_eq!(quality, None);
            }
            other => panic!("expected Screenshot, got {other:?}"),
        }
    }

    // The generic command endpoint still accepts Screenshot.
    let (code, body) = http(
        addr,
        "POST",
        "/api/agents/snap-agent/command?token=secret",
        None,
        Some(r#"{"action":"screenshot"}"#),
    )
    .await;
    assert_eq!(code, 200, "{}", String::from_utf8_lossy(&body));
    let value: serde_json::Value = parse(&body);
    assert_eq!(value["ok"], true);
    assert_eq!(value["data"]["jpeg_base64"], encoded);
    match cmd_rx.recv().await {
        Some(Command::Screenshot { max_width, quality }) => {
            assert_eq!(max_width, None);
            assert_eq!(quality, None);
        }
        other => panic!("expected Screenshot, got {other:?}"),
    }

    agent.abort();
}

#[cfg_attr(test, test)]
fn rest_agent_status_contains_no_master_token() {
    block_on(rest_agent_status_contains_no_master_token_async());
}

async fn rest_agent_status_contains_no_master_token_async() {
    let (addr, hub) = start_server("master-token-xyz").await;

    // Register a real agent and report a media-active status, then assert the
    // REST agent-status payload never echoes the master token or a viewer URL.
    let agent = tokio::spawn(async move {
        let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{addr}/agent"))
            .await
            .unwrap();
        send_json(&mut ws, &hello("status-agent", "master-token-xyz")).await;
        assert!(matches!(
            next_server(&mut ws).await,
            Some(ServerMsg::Welcome { .. })
        ));
        let mut st = AgentStatus {
            agent_id: "status-agent".into(),
            hostname: "status-agent".into(),
            os: "test".into(),
            version: VERSION.into(),
            ..Default::default()
        };
        st.media = Some(screen_spy_proto::MediaStatus {
            active: true,
            ..Default::default()
        });
        send_json(&mut ws, &AgentMsg::Status { status: st }).await;
        while let Some(message) = next_msg(&mut ws).await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    });

    wait_for_agents(&hub, &["status-agent"]).await;
    // Give the status message a beat to land so `media` is present below.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let (code, body) = http(addr, "GET", "/api/agents", Some("master-token-xyz"), None).await;
    assert_eq!(code, 200);
    let text = String::from_utf8_lossy(&body);
    assert!(
        !text.contains("master-token-xyz"),
        "REST agent status leaked the master token: {text}"
    );
    assert!(
        !text.contains("rtsp://"),
        "REST agent status leaked an RTSP URL"
    );
    assert!(
        !text.contains("/media/hls/"),
        "REST agent status leaked an HLS URL"
    );
    assert!(
        !text.contains("snapshot?token="),
        "REST agent status leaked a snapshot URL"
    );

    agent.abort();
}

#[cfg(feature = "test-support")]
pub(crate) fn cases() -> Vec<(&'static str, fn())> {
    vec![
        (
            "health_is_open_and_api_requires_token",
            health_is_open_and_api_requires_token,
        ),
        (
            "agent_with_bad_token_is_rejected",
            agent_with_bad_token_is_rejected,
        ),
        (
            "ui_with_bad_token_is_rejected",
            ui_with_bad_token_is_rejected,
        ),
        (
            "command_to_unknown_agent_errors",
            command_to_unknown_agent_errors,
        ),
        (
            "full_roundtrip_watch_live_download",
            full_roundtrip_watch_live_download,
        ),
        ("command_post_reaches_agent", command_post_reaches_agent),
        (
            "display_name_is_reported_and_falls_back",
            display_name_is_reported_and_falls_back,
        ),
        (
            "snapshot_endpoint_returns_jpeg_bytes",
            snapshot_endpoint_returns_jpeg_bytes,
        ),
        (
            "rest_agent_status_contains_no_master_token",
            rest_agent_status_contains_no_master_token,
        ),
    ]
}
