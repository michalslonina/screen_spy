//! Route-level tests for the ONVIF SOAP services: auth accept/reject,
//! dispatch, and the unknown-profile fault. The WS-Discovery network round
//! trip is exercised by `scripts/onvif-e2e.sh`; the Probe/ProbeMatches XML is
//! pinned in `onvif.rs`.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use sha1::{Digest, Sha1};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::hub::AgentHandle;
use crate::{onvif, Hub};

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime")
        .block_on(future)
}

async fn start_server(token: &str) -> (SocketAddr, Arc<Hub>) {
    let hub = Arc::new(Hub::new(token.to_string()));
    let router = onvif::test_router(hub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (addr, hub)
}

/// Register a minimal fake agent in the hub's registry.
fn fake_agent(hub: &Arc<Hub>, id: &str) {
    let (tx, _rx) = tokio::sync::mpsc::channel(1);
    let (live_tx, _) = tokio::sync::broadcast::channel(1);
    let handle = Arc::new(AgentHandle {
        id: id.to_string(),
        conn_id: 1,
        hostname: id.to_string(),
        os: "test".to_string(),
        version: "0.0.0".to_string(),
        display_name: Some(format!("{id}-display")),
        capabilities: screen_spy_proto::Capabilities::default(),
        tx,
        pending: Mutex::new(HashMap::new()),
        live_tx,
        status: Mutex::new(screen_spy_proto::AgentStatus::default()),
        connected_at: Instant::now(),
        last_seen: Mutex::new(Instant::now()),
        watchers: AtomicUsize::new(0),
        shutdown: tokio_util::sync::CancellationToken::new(),
    });
    hub.agents.insert(id.to_string(), handle);
}

async fn post(addr: SocketAddr, path: &str, body: &str, auth: Option<&str>) -> (u16, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\n\
         Content-Type: application/soap+xml; charset=utf-8\r\n\
         Content-Length: {}\r\n",
        body.len()
    );
    if let Some(auth) = auth {
        request.push_str(&format!("Authorization: {auth}\r\n"));
    }
    request.push_str("Connection: close\r\n\r\n");
    request.push_str(body);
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

fn body_text(body: &[u8]) -> String {
    String::from_utf8_lossy(body).into_owned()
}

fn get_profiles() -> String {
    soap_envelope("<trt:GetProfiles xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\"/>")
}

fn get_stream_uri(profile: &str) -> String {
    soap_envelope(&format!(
        "<trt:GetStreamUri xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\">\
         <trt:StreamSetup><tt:Stream xmlns:tt=\"http://www.onvif.org/ver10/schema\">RTP-Unicast</tt:Stream>\
         <tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>\
         <trt:ProfileToken>{profile}</trt:ProfileToken></trt:GetStreamUri>"
    ))
}

fn soap_envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><env:Envelope xmlns:env=\"http://www.w3.org/2003/05/soap-envelope\"><env:Header/><env:Body>{body}</env:Body></env:Envelope>"
    )
}

/// A WS-Security UsernameToken with PasswordDigest, exactly what onvif-zeep
/// signs when `encrypt=True` (Home Assistant's default).
fn wsse_digest_envelope(operation_body: &str, username: &str, password: &str) -> String {
    let nonce = b"0123456789abcdef";
    let created = "2026-11-28T12:00:00Z";
    let mut hasher = Sha1::new();
    hasher.update(nonce);
    hasher.update(created.as_bytes());
    hasher.update(password.as_bytes());
    let digest = BASE64.encode(hasher.finalize());
    let security = format!(
        "<wsse:Security xmlns:wsse=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd\" \
         xmlns:wsu=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd\">\
         <wsse:UsernameToken><wsse:Username>{username}</wsse:Username>\
         <wsse:Password Type=\"http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest\">{digest}</wsse:Password>\
         <wsse:Nonce>{}</wsse:Nonce><wsu:Created>{created}</wsu:Created>\
         </wsse:UsernameToken></wsse:Security>",
        BASE64.encode(nonce),
    );
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><env:Envelope xmlns:env=\"http://www.w3.org/2003/05/soap-envelope\">\
         <env:Header>{security}</env:Header><env:Body>{operation_body}</env:Body></env:Envelope>"
    )
}

#[cfg_attr(test, test)]
fn onvif_rejects_unauthenticated_and_wrong_credentials() {
    block_on(onvif_rejects_unauthenticated_and_wrong_credentials_async());
}

async fn onvif_rejects_unauthenticated_and_wrong_credentials_async() {
    let (addr, _hub) = start_server("secret").await;
    let profiles = get_profiles();

    // No credentials.
    let (code, body) = post(addr, "/onvif/media_service", &profiles, None).await;
    assert_eq!(code, 401, "unauthenticated request must be rejected");
    assert!(body_text(&body).contains("<env:Fault>"));

    // Wrong Basic password.
    let bad_basic = format!("Basic {}", BASE64.encode("cam:wrong"));
    let (code, _) = post(addr, "/onvif/media_service", &profiles, Some(&bad_basic)).await;
    assert_eq!(code, 401);

    // Wrong WS-Security digest.
    let bad_wsse = wsse_digest_envelope(
        "<trt:GetProfiles xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\"/>",
        "cam",
        "wrong",
    );
    let (code, _) = post(addr, "/onvif/media_service", &bad_wsse, None).await;
    assert_eq!(code, 401);
}

#[cfg_attr(test, test)]
fn onvif_basic_auth_returns_profiles_and_stream_uri() {
    block_on(onvif_basic_auth_returns_profiles_and_stream_uri_async());
}

async fn onvif_basic_auth_returns_profiles_and_stream_uri_async() {
    let (addr, hub) = start_server("secret").await;
    fake_agent(&hub, "cam");
    let basic = format!("Basic {}", BASE64.encode("cam:secret"));

    let (code, body) = post(addr, "/onvif/media_service", &get_profiles(), Some(&basic)).await;
    assert_eq!(code, 200, "{}", body_text(&body));
    let text = body_text(&body);
    assert!(text.contains("<trt:GetProfilesResponse>"), "{text}");
    assert!(text.contains("token=\"cam\""), "{text}");
    assert!(text.contains("cam-display"), "{text}");

    let (code, body) = post(
        addr,
        "/onvif/media_service",
        &get_stream_uri("cam"),
        Some(&basic),
    )
    .await;
    assert_eq!(code, 200, "{}", body_text(&body));
    let text = body_text(&body);
    assert!(text.contains("<trt:GetStreamUriResponse>"), "{text}");
    assert!(
        text.contains("<tt:Uri>rtsp://cam:"),
        "unexpected stream URI: {text}"
    );
    assert!(
        text.contains("@127.0.0.1:8554/live/cam"),
        "unexpected stream URI: {text}"
    );
    assert!(
        !text.contains("rtsp://cam:secret@"),
        "master token leaked into GetStreamUri: {text}"
    );
}

#[cfg_attr(test, test)]
fn onvif_wsse_digest_auth_is_accepted() {
    block_on(onvif_wsse_digest_auth_is_accepted_async());
}

async fn onvif_wsse_digest_auth_is_accepted_async() {
    let (addr, _hub) = start_server("secret").await;
    let envelope = wsse_digest_envelope(
        "<tds:GetDeviceInformation xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"/>",
        "cam",
        "secret",
    );
    let (code, body) = post(addr, "/onvif/device_service", &envelope, None).await;
    assert_eq!(code, 200, "{}", body_text(&body));
    let text = body_text(&body);
    assert!(text.contains("screen-spy"), "{text}");
    assert!(
        text.contains("<tds:GetDeviceInformationResponse>"),
        "{text}"
    );
}

#[cfg_attr(test, test)]
fn onvif_get_system_date_and_time_is_public() {
    block_on(onvif_get_system_date_and_time_is_public_async());
}

async fn onvif_get_system_date_and_time_is_public_async() {
    let (addr, _hub) = start_server("secret").await;
    let envelope = soap_envelope(
        "<tds:GetSystemDateAndTime xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"/>",
    );
    // No Authorization header and no WS-Security header: the time-sync
    // bootstrap is the one operation that must not require credentials.
    let (code, body) = post(addr, "/onvif/device_service", &envelope, None).await;
    assert_eq!(code, 200, "{}", body_text(&body));
    let text = body_text(&body);
    assert!(
        text.contains("<tds:GetSystemDateAndTimeResponse>"),
        "{text}"
    );
    assert!(text.contains("<tt:UTCDateTime>"), "{text}");

    // Every other operation still requires credentials.
    let (code, _) = post(
        addr,
        "/onvif/device_service",
        &soap_envelope(
            "<tds:GetDeviceInformation xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\"/>",
        ),
        None,
    )
    .await;
    assert_eq!(code, 401);
}

#[cfg_attr(test, test)]
fn onvif_unknown_profile_is_a_soap_fault() {
    block_on(onvif_unknown_profile_is_a_soap_fault_async());
}

async fn onvif_unknown_profile_is_a_soap_fault_async() {
    let (addr, hub) = start_server("secret").await;
    fake_agent(&hub, "cam");
    let basic = format!("Basic {}", BASE64.encode("cam:secret"));

    let (code, body) = post(
        addr,
        "/onvif/media_service",
        &get_stream_uri("ghost"),
        Some(&basic),
    )
    .await;
    assert_eq!(code, 500, "{}", body_text(&body));
    let text = body_text(&body);
    assert!(text.contains("<env:Fault>"), "{text}");
    assert!(text.contains("unknown profile token"), "{text}");

    // An unknown operation is also a fault, not a 200.
    let unknown = soap_envelope("<trt:Bogus xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\"/>");
    let (code, body) = post(addr, "/onvif/media_service", &unknown, Some(&basic)).await;
    assert_eq!(code, 500, "{}", body_text(&body));
    assert!(body_text(&body).contains("<env:Fault>"));
}

#[cfg_attr(test, test)]
fn onvif_snapshot_uri_carries_a_scoped_token_not_the_master() {
    block_on(onvif_snapshot_uri_carries_a_scoped_token_not_the_master_async());
}

async fn onvif_snapshot_uri_carries_a_scoped_token_not_the_master_async() {
    let (addr, hub) = start_server("secret").await;
    fake_agent(&hub, "cam");
    let basic = format!("Basic {}", BASE64.encode("cam:secret"));
    let get_snapshot = soap_envelope(
        "<trt:GetSnapshotUri xmlns:trt=\"http://www.onvif.org/ver10/media/wsdl\">\
         <trt:ProfileToken>cam</trt:ProfileToken></trt:GetSnapshotUri>",
    );
    let (code, body) = post(addr, "/onvif/media_service", &get_snapshot, Some(&basic)).await;
    assert_eq!(code, 200, "{}", body_text(&body));
    let text = body_text(&body);
    assert!(text.contains("<trt:GetSnapshotUriResponse>"), "{text}");

    let uri = text
        .find("<tt:Uri>")
        .and_then(|start| {
            let rest = &text[start + "<tt:Uri>".len()..];
            rest.find("</tt:Uri>").map(|end| &rest[..end])
        })
        .unwrap_or_else(|| panic!("missing <tt:Uri> in {text}"));
    assert!(
        uri.starts_with("/api/agents/cam/snapshot?token="),
        "unexpected snapshot URI: {uri}"
    );
    assert!(
        !uri.contains("secret"),
        "master token leaked into snapshot URI: {uri}"
    );
    let token = uri.rsplit_once("token=").expect("snapshot token").1;
    assert!(
        screen_spy_media::verify_playback_token("secret", "cam", token),
        "snapshot token must be cam's playback token: {token}"
    );
    assert!(!screen_spy_media::verify_playback_token(
        "secret", "other", token
    ));
}

#[cfg(feature = "test-support")]
pub(crate) fn cases() -> Vec<(&'static str, fn())> {
    vec![
        (
            "onvif_rejects_unauthenticated_and_wrong_credentials",
            onvif_rejects_unauthenticated_and_wrong_credentials,
        ),
        (
            "onvif_basic_auth_returns_profiles_and_stream_uri",
            onvif_basic_auth_returns_profiles_and_stream_uri,
        ),
        (
            "onvif_wsse_digest_auth_is_accepted",
            onvif_wsse_digest_auth_is_accepted,
        ),
        (
            "onvif_get_system_date_and_time_is_public",
            onvif_get_system_date_and_time_is_public,
        ),
        (
            "onvif_unknown_profile_is_a_soap_fault",
            onvif_unknown_profile_is_a_soap_fault,
        ),
        (
            "onvif_snapshot_uri_carries_a_scoped_token_not_the_master",
            onvif_snapshot_uri_carries_a_scoped_token_not_the_master,
        ),
    ]
}
