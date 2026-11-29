//! ONVIF Profile S device: WS-Discovery plus Device and Media SOAP services.
//!
//! One ONVIF device represents the whole server. Each connected agent is one
//! media profile (token = agent id), and [`GetStreamUri`]/[`GetSnapshotUri`]
//! resolve a profile token against the agent registry, reusing the media
//! plane's RTSP/snapshot URLs rather than minting new ones. Both URLs carry a
//! signed, agent-scoped playback token, never the master token.
//!
//! Authentication accepts what real Home Assistant installs send (the
//! `onvif-zeep` client, which signs SOAP requests with a WS-Security
//! UsernameToken PasswordDigest by default), plus PasswordText, HTTP Basic,
//! and HTTP Digest. The credential pair is the RTSP pair: username is the
//! agent id, password is the server token. Unauthenticated requests are
//! rejected before any operation runs, and the token is never logged.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::Router;
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use chrono::{Datelike, Timelike};
use sha1::{Digest, Sha1};
use tokio::net::UdpSocket;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::config::OnvifConfig;
use crate::hub::token_matches;
use crate::Hub;

const SOAP12: &str = "http://www.w3.org/2003/05/soap-envelope";
const TDS: &str = "http://www.onvif.org/ver10/device/wsdl";
const TRT: &str = "http://www.onvif.org/ver10/media/wsdl";
const TT: &str = "http://www.onvif.org/ver10/schema";
const WSA: &str = "http://schemas.xmlsoap.org/ws/2004/08/addressing";
const TER: &str = "http://www.onvif.org/ver10/error";
const DN: &str = "http://www.onvif.org/ver10/network/wsdl";
const DISCOVERY: &str = "http://schemas.xmlsoap.org/ws/2005/04/discovery";
const WSSE: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd";
const WSU: &str =
    "http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd";

const DEVICE_PATH: &str = "/onvif/device_service";
const MEDIA_PATH: &str = "/onvif/media_service";
const WSD_GROUP: std::net::Ipv4Addr = std::net::Ipv4Addr::new(239, 255, 255, 250);
const WSD_PORT: u16 = 3702;

const PROFILE_WIDTH: u32 = 1280;
const PROFILE_HEIGHT: u32 = 720;
const PROFILE_FPS: u32 = 10;
const PROFILE_BITRATE: u32 = 2500;

/// Shared state for the SOAP and WS-Discovery halves.
#[derive(Clone)]
struct OnvifState {
    hub: Arc<Hub>,
    base: String,
    uuid: String,
    scopes: String,
}

/// Start the ONVIF device: bind the SOAP HTTP listener and the WS-Discovery
/// UDP socket (failures are fatal), then run both under `cancel`. Hello is
/// announced on start and Bye on stop.
pub async fn start(
    hub: Arc<Hub>,
    cfg: OnvifConfig,
    cancel: CancellationToken,
) -> Result<tokio::task::JoinHandle<()>> {
    let base = base_url(&cfg);
    let uuid = device_uuid(&cfg.bind, &machine_hostname());
    let state = OnvifState {
        hub,
        base,
        uuid,
        scopes: discovery_scopes(),
    };

    let listener = tokio::net::TcpListener::bind(&cfg.bind)
        .await
        .with_context(|| format!("binding ONVIF listener {}", cfg.bind))?;
    let socket = UdpSocket::bind(("0.0.0.0", WSD_PORT))
        .await
        .with_context(|| format!("binding WS-Discovery UDP 0.0.0.0:{WSD_PORT}"))?;
    let _ = socket.set_multicast_loop_v4(true);
    if let Err(err) = socket.join_multicast_v4(WSD_GROUP, std::net::Ipv4Addr::UNSPECIFIED) {
        // Unicast probes still work; LAN multicast discovery needs this join.
        warn!(error = %err, "could not join the WS-Discovery multicast group");
    }

    info!(bind = %cfg.bind, base = %state.base, "onvif device enabled");
    let router = build_router(state.clone());

    Ok(tokio::spawn(async move {
        let socket = Arc::new(socket);
        let _ = wsd_send(&socket, &hello_xml(&state, next_message_id())).await;

        let soap = tokio::spawn({
            let cancel = cancel.clone();
            async move {
                let shutdown = cancel.clone();
                match axum::serve(listener, router)
                    .with_graceful_shutdown(async move { shutdown.cancelled().await })
                    .await
                {
                    Ok(()) => info!("onvif soap server stopped"),
                    Err(err) => {
                        error!(error = %err, "onvif soap server failed");
                        cancel.cancel();
                    }
                }
            }
        });

        wsd_loop(&socket, &state, &cancel).await;
        let _ = tokio::time::timeout(Duration::from_secs(5), soap).await;
    }))
}

fn build_router(state: OnvifState) -> Router {
    Router::new()
        .route(DEVICE_PATH, post(device_service))
        .route(MEDIA_PATH, post(media_service))
        .with_state(state)
}

/// The ONVIF origin advertised in XAddrs and service URLs.
fn base_url(cfg: &OnvifConfig) -> String {
    if let Some(base) = cfg
        .public_base_url
        .as_deref()
        .map(str::trim)
        .filter(|base| !base.is_empty())
    {
        return base.trim_end_matches('/').to_string();
    }
    match cfg.bind.parse::<SocketAddr>() {
        Ok(addr) if !addr.ip().is_unspecified() => {
            let host = addr.ip().to_string();
            let host = if host.contains(':') {
                format!("[{host}]")
            } else {
                host
            };
            format!("http://{host}:{}", addr.port())
        }
        // A wildcard bind without `public_base_url` is rejected by
        // `OnvifConfig::validate()`, so this fallback is only reachable when
        // the bind is unparseable (which the listener bind fails on next).
        _ => "http://127.0.0.1:8080".to_string(),
    }
}

/// Stable device UUID from non-secret material: the configured bind plus the
/// machine hostname. WS-Discovery broadcasts it unauthenticated, so it must
/// not reveal anything derived from the token.
fn device_uuid(bind: &str, hostname: &str) -> String {
    let digest = Sha1::digest(format!("{bind}\0{hostname}").as_bytes());
    format_uuid(digest.as_slice())
}

fn machine_hostname() -> String {
    hostname::get()
        .map(|h| h.to_string_lossy().to_string())
        .unwrap_or_else(|_| "unknown".to_string())
}

fn format_uuid(bytes: &[u8]) -> String {
    let h = hex(bytes);
    format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &h[0..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..32]
    )
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn discovery_scopes() -> String {
    [
        "onvif://www.onvif.org/type/video_encoder",
        "onvif://www.onvif.org/type/audio_encoder",
        "onvif://www.onvif.org/Profile/Streaming",
        "onvif://www.onvif.org/Profile/S",
        "onvif://www.onvif.org/name/screen-spy",
        "onvif://www.onvif.org/hardware/Screen-Spy-Server",
    ]
    .join(" ")
}

// ------------------------------------------------------------------- SOAP HTTP

async fn device_service(
    State(state): State<OnvifState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(state, Service::Device, &headers, &body)
}

async fn media_service(
    State(state): State<OnvifState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle(state, Service::Media, &headers, &body)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Service {
    Device,
    Media,
}

fn handle(state: OnvifState, service: Service, headers: &HeaderMap, body: &Bytes) -> Response {
    let xml = std::str::from_utf8(body).unwrap_or("");
    let operation = operation_name(xml).unwrap_or_default();
    // GetSystemDateAndTime is the ONVIF time-sync bootstrap: onvif-zeep calls
    // it without credentials (its adjust_time path) so a client can learn the
    // device clock before it signs a WS-Security UsernameToken.
    let public = service == Service::Device && operation == "GetSystemDateAndTime";
    if !public && !authenticate(&state.hub.token, headers, xml) {
        return auth_required();
    }
    let result: Result<String, (String, String)> =
        dispatch(&state, service, &operation, headers, xml);
    match result {
        Ok(body) => soap_response(&body),
        Err((subcode, reason)) => fault_response(&subcode, &reason),
    }
}

fn dispatch(
    state: &OnvifState,
    service: Service,
    operation: &str,
    headers: &HeaderMap,
    xml: &str,
) -> Result<String, (String, String)> {
    match (service, operation) {
        (Service::Device, "GetDeviceInformation") => Ok(device_information(state)),
        (Service::Device, "GetSystemDateAndTime") => Ok(system_date_time()),
        (Service::Device, "GetCapabilities") => Ok(capabilities(state)),
        (Service::Device, "GetServices") => Ok(services(state)),
        (Service::Device, "GetScopes") => Ok(scopes_response(state)),
        (Service::Media, "GetProfiles") => Ok(profiles(state)),
        (Service::Media, "GetVideoSources") => Ok(video_sources(state)),
        (Service::Media, "GetVideoSourceConfigurations") => Ok(video_source_configurations(state)),
        (Service::Media, "GetVideoEncoderConfigurations") => {
            Ok(video_encoder_configurations(state))
        }
        (Service::Media, "GetServiceCapabilities") => Ok(media_service_capabilities()),
        (Service::Media, "GetStreamUri") => stream_uri(state, headers, xml),
        (Service::Media, "GetSnapshotUri") => snapshot_uri(state, xml),
        _ => Err((
            "ter:ActionNotSupported".to_string(),
            format!("unsupported operation: {operation}"),
        )),
    }
}

// ---------------------------------------------------------------- authentication

/// True when the request carries one of the accepted credential schemes. The
/// password is always the server token; the username is the agent id.
fn authenticate(token: &str, headers: &HeaderMap, xml: &str) -> bool {
    // WS-Security UsernameToken in the SOAP header (what onvif-zeep sends).
    if let (Some(user), Some(pass)) = (element_text(xml, "Username"), element_text(xml, "Password"))
    {
        let ptype = element_attr(xml, "Password", "Type").unwrap_or_default();
        if !valid_username(&user) {
            return false;
        }
        if ptype.ends_with("PasswordDigest") {
            let nonce = element_text(xml, "Nonce").unwrap_or_default();
            let created = element_text(xml, "Created").unwrap_or_default();
            return verify_password_digest(&nonce, &created, token, &pass);
        }
        return token_matches(token, Some(&pass));
    }

    let Some(value) = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
    else {
        return false;
    };
    if let Some(rest) = value.strip_prefix("Basic ") {
        return verify_basic(token, rest.trim());
    }
    if let Some(rest) = value.strip_prefix("Digest ") {
        return verify_digest(token, "POST", rest.trim());
    }
    false
}

fn valid_username(user: &str) -> bool {
    screen_spy_media::valid_media_agent_id(user)
}

fn verify_basic(token: &str, encoded: &str) -> bool {
    let Ok(decoded) = BASE64.decode(encoded) else {
        return false;
    };
    let decoded = String::from_utf8_lossy(&decoded);
    let Some((user, pass)) = decoded.split_once(':') else {
        return false;
    };
    valid_username(user) && token_matches(token, Some(pass))
}

fn verify_password_digest(
    nonce_b64: &str,
    created: &str,
    password: &str,
    digest_b64: &str,
) -> bool {
    let Ok(nonce) = BASE64.decode(nonce_b64.trim()) else {
        return false;
    };
    let mut hasher = Sha1::new();
    hasher.update(&nonce);
    hasher.update(created.as_bytes());
    hasher.update(password.as_bytes());
    let expected = BASE64.encode(hasher.finalize());
    screen_spy_common::token_matches(&expected, Some(digest_b64.trim()))
}

fn verify_digest(token: &str, method: &str, header: &str) -> bool {
    let Some(params) = parse_digest_params(header) else {
        return false;
    };
    let (Some(username), Some(realm), Some(nonce), Some(uri), Some(response)) = (
        params.get("username"),
        params.get("realm"),
        params.get("nonce"),
        params.get("uri"),
        params.get("response"),
    ) else {
        return false;
    };
    if !valid_username(username) {
        return false;
    }
    let ha1 = md5_hex(format!("{username}:{realm}:{token}"));
    let ha2 = md5_hex(format!("{method}:{uri}"));
    let expected = match params.get("qop") {
        Some(qop) => {
            let nc = params.get("nc").cloned().unwrap_or_default();
            let cnonce = params.get("cnonce").cloned().unwrap_or_default();
            md5_hex(format!("{ha1}:{nonce}:{nc}:{cnonce}:{qop}:{ha2}"))
        }
        None => md5_hex(format!("{ha1}:{nonce}:{ha2}")),
    };
    expected.eq_ignore_ascii_case(response)
}

/// Parse a `Digest username="u", realm="r", ...` header into a lowercase map.
fn parse_digest_params(header: &str) -> Option<HashMap<String, String>> {
    let mut map = HashMap::new();
    for part in header.split(',') {
        let part = part.trim();
        let (key, value) = part.split_once('=')?;
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        let value = value
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(value);
        map.insert(key, value.to_string());
    }
    Some(map)
}

// ------------------------------------------------------------------ SOAP XML

fn soap_envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <env:Envelope xmlns:env=\"{SOAP12}\" xmlns:tds=\"{TDS}\" xmlns:trt=\"{TRT}\" \
         xmlns:tt=\"{TT}\" xmlns:wsa=\"{WSA}\" xmlns:ter=\"{TER}\" xmlns:d=\"{DISCOVERY}\" \
         xmlns:dn=\"{DN}\" xmlns:wsse=\"{WSSE}\" xmlns:wsu=\"{WSU}\">\
         <env:Header/><env:Body>{body}</env:Body></env:Envelope>"
    )
}

fn soap_response(body: &str) -> Response {
    (
        [(header::CONTENT_TYPE, "application/soap+xml; charset=utf-8")],
        soap_envelope(body),
    )
        .into_response()
}

fn fault_response(subcode: &str, reason: &str) -> Response {
    let fault = format!(
        "<env:Fault><env:Code><env:Value>env:Sender</env:Value>\
         <env:Subcode><env:Value>{subcode}</env:Value></env:Subcode></env:Code>\
         <env:Reason><env:Text xml:lang=\"en\">{}</env:Text></env:Reason></env:Fault>",
        esc(reason)
    );
    let mut response = soap_response(&fault);
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response
}

fn auth_required() -> Response {
    let nonce = next_message_id();
    let digest_challenge =
        format!("Digest realm=\"screen-spy\", qop=\"auth\", nonce=\"{nonce}\", algorithm=MD5");
    let mut response = fault_response("ter:NotAuthorized", "authentication required");
    *response.status_mut() = StatusCode::UNAUTHORIZED;
    let headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&digest_challenge) {
        headers.insert(header::WWW_AUTHENTICATE, value);
    }
    headers.append(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static("Basic realm=\"screen-spy\""),
    );
    response
}

fn esc(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Reverse the five predefined XML entities for the small text fields we read.
fn unesc(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// `(agent_id, display_name)` pairs, sorted by agent id for stable output.
fn agents(state: &OnvifState) -> Vec<(String, String)> {
    let mut list: Vec<(String, String)> = state
        .hub
        .agents
        .iter()
        .map(|entry| {
            let handle = entry.value();
            (handle.id.clone(), handle.resolved_display_name())
        })
        .collect();
    list.sort();
    list
}

fn device_information(state: &OnvifState) -> String {
    let serial = state.uuid.trim_start_matches("urn:uuid:");
    format!(
        "<tds:GetDeviceInformationResponse>\
         <tds:Manufacturer>screen-spy</tds:Manufacturer>\
         <tds:Model>Screen Spy Server</tds:Model>\
         <tds:FirmwareVersion>{}</tds:FirmwareVersion>\
         <tds:SerialNumber>{}</tds:SerialNumber>\
         <tds:HardwareId>{}</tds:HardwareId>\
         </tds:GetDeviceInformationResponse>",
        screen_spy_proto::VERSION,
        esc(serial),
        esc(serial),
    )
}

fn system_date_time() -> String {
    let now = chrono::Utc::now();
    format!(
        "<tds:GetSystemDateAndTimeResponse><tds:SystemDateAndTime>\
         <tt:DateTimeType>Manual</tt:DateTimeType>\
         <tt:DaylightSavings>false</tt:DaylightSavings>\
         <tt:TimeZone><tt:TZ>UTC</tt:TZ></tt:TimeZone>\
         <tt:UTCDateTime>\
         <tt:Time><tt:Hour>{}</tt:Hour><tt:Minute>{}</tt:Minute><tt:Second>{}</tt:Second></tt:Time>\
         <tt:Date><tt:Year>{}</tt:Year><tt:Month>{}</tt:Month><tt:Day>{}</tt:Day></tt:Date>\
         </tt:UTCDateTime>\
         </tds:SystemDateAndTime></tds:GetSystemDateAndTimeResponse>",
        now.hour(),
        now.minute(),
        now.second(),
        now.year(),
        now.month(),
        now.day(),
    )
}

fn capabilities(state: &OnvifState) -> String {
    format!(
        "<tds:GetCapabilitiesResponse><tds:Capabilities>\
         <tt:Device><tt:XAddr>{base}{DEVICE_PATH}</tt:XAddr>\
         <tt:Network><tt:IPFilter>false</tt:IPFilter><tt:ZeroConfiguration>false</tt:ZeroConfiguration>\
         <tt:IPVersionFilter>false</tt:IPVersionFilter></tt:Network>\
         <tt:System><tt:DiscoveryResolve>false</tt:DiscoveryResolve><tt:DiscoveryBye>true</tt:DiscoveryBye>\
         <tt:RemoteDiscovery>false</tt:RemoteDiscovery><tt:SystemBackup>false</tt:SystemBackup>\
         <tt:SystemLogging>false</tt:SystemLogging><tt:FirmwareUpgrade>false</tt:FirmwareUpgrade></tt:System>\
         <tt:IO><tt:InputConnectors>0</tt:InputConnectors><tt:RelayOutputs>0</tt:RelayOutputs></tt:IO>\
         <tt:Security><tt:TLS1.1>false</tt:TLS1.1><tt:TLS1.2>true</tt:TLS1.2><tt:OnboardKeyGeneration>false</tt:OnboardKeyGeneration>\
         <tt:AccessPolicyConfig>false</tt:AccessPolicyConfig><tt:X.509Token>false</tt:X.509Token><tt:SAMLToken>false</tt:SAMLToken>\
         <tt:KerberosToken>false</tt:KerberosToken><tt:RELToken>false</tt:RELToken></tt:Security>\
         </tt:Device>\
         <tt:Media><tt:XAddr>{base}{MEDIA_PATH}</tt:XAddr>\
         <tt:StreamingCapabilities><tt:RTPMulticast>false</tt:RTPMulticast><tt:RTP_TCP>true</tt:RTP_TCP>\
         <tt:RTP_RTSP_TCP>true</tt:RTP_RTSP_TCP><tt:RTSPWebSocket>false</tt:RTSPWebSocket></tt:StreamingCapabilities>\
         <tt:ProfileCapabilities><tt:MaximumNumberOfProfiles>64</tt:MaximumNumberOfProfiles></tt:ProfileCapabilities>\
         </tt:Media>\
         </tds:Capabilities></tds:GetCapabilitiesResponse>",
        base = state.base
    )
}

fn services(state: &OnvifState) -> String {
    format!(
        "<tds:GetServicesResponse>\
         <tds:Service><tds:Namespace>{TDS}</tds:Namespace><tds:XAddr>{base}{DEVICE_PATH}</tds:XAddr>\
         <tds:Version><tt:Major>2</tt:Major><tt:Minor>6</tt:Minor></tds:Version></tds:Service>\
         <tds:Service><tds:Namespace>{TRT}</tds:Namespace><tds:XAddr>{base}{MEDIA_PATH}</tds:XAddr>\
         <tds:Version><tt:Major>2</tt:Major><tt:Minor>6</tt:Minor></tds:Version></tds:Service>\
         </tds:GetServicesResponse>",
        base = state.base
    )
}

fn scopes_response(state: &OnvifState) -> String {
    format!(
        "<tds:GetScopesResponse><tds:Scopes>{}</tds:Scopes></tds:GetScopesResponse>",
        esc(&state.scopes)
    )
}

fn media_service_capabilities() -> String {
    "<trt:GetServiceCapabilitiesResponse><trt:Capabilities>\
     <trt:ProfileCapabilities MaximumNumberOfProfiles=\"64\"/>\
     <trt:StreamingCapabilities RTPMulticast=\"false\" RTP_TCP=\"true\" RTP_RTSP_TCP=\"true\"/>\
     </trt:Capabilities></trt:GetServiceCapabilitiesResponse>"
        .to_string()
}

fn video_source_configuration(id: &str) -> String {
    format!(
        "<tt:VideoSourceConfiguration token=\"{id}\">\
         <tt:Name>{id}</tt:Name><tt:SourceToken>{id}</tt:SourceToken>\
         <tt:Bounds x=\"0\" y=\"0\" width=\"{PROFILE_WIDTH}\" height=\"{PROFILE_HEIGHT}\"/>\
         </tt:VideoSourceConfiguration>",
        id = esc(id),
    )
}

fn video_encoder_configuration(id: &str) -> String {
    format!(
        "<trt:VideoEncoderConfiguration token=\"{id}\">\
         <tt:Name>{id}</tt:Name><tt:Encoding>H264</tt:Encoding>\
         <tt:Resolution><tt:Width>{PROFILE_WIDTH}</tt:Width><tt:Height>{PROFILE_HEIGHT}</tt:Height></tt:Resolution>\
         <tt:Quality>5</tt:Quality>\
         <tt:RateControl><tt:FrameRateLimit>{PROFILE_FPS}</tt:FrameRateLimit>\
         <tt:EncodingInterval>1</tt:EncodingInterval><tt:BitrateLimit>{PROFILE_BITRATE}</tt:BitrateLimit></tt:RateControl>\
         <tt:H264><tt:GovLength>20</tt:GovLength><tt:H264Profile>High</tt:H264Profile></tt:H264>\
         <tt:SessionTimeout>PT60S</tt:SessionTimeout>\
         </trt:VideoEncoderConfiguration>",
        id = esc(id),
    )
}

fn profiles(state: &OnvifState) -> String {
    let mut body = String::from("<trt:GetProfilesResponse><trt:Profiles>");
    for (id, name) in agents(state) {
        body.push_str(&format!(
            "<trt:Profile token=\"{id}\" fixed=\"false\"><tt:Name>{}</tt:Name>\
             {}{}<tt:PTZConfiguration token=\"{id}\"><tt:Name>{id}</tt:Name><tt:PTZNodeToken/></tt:PTZConfiguration>\
             </trt:Profile>",
            esc(&name),
            video_source_configuration(&id),
            video_encoder_configuration(&id),
            id = esc(&id),
        ));
    }
    body.push_str("</trt:Profiles></trt:GetProfilesResponse>");
    body
}

fn video_sources(state: &OnvifState) -> String {
    let mut body = String::from("<trt:GetVideoSourcesResponse><trt:VideoSources>");
    for (id, _) in agents(state) {
        body.push_str(&format!(
            "<tt:VideoSource token=\"{id}\"><tt:Framerate>{PROFILE_FPS}</tt:Framerate>\
             <tt:Resolution><tt:Width>{PROFILE_WIDTH}</tt:Width><tt:Height>{PROFILE_HEIGHT}</tt:Height></tt:Resolution>\
             </tt:VideoSource>",
            id = esc(&id),
        ));
    }
    body.push_str("</trt:VideoSources></trt:GetVideoSourcesResponse>");
    body
}

fn video_source_configurations(state: &OnvifState) -> String {
    let mut body = String::from("<trt:GetVideoSourceConfigurationsResponse><trt:Configurations>");
    for (id, _) in agents(state) {
        body.push_str(&video_source_configuration(&id));
    }
    body.push_str("</trt:Configurations></trt:GetVideoSourceConfigurationsResponse>");
    body
}

fn video_encoder_configurations(state: &OnvifState) -> String {
    let mut body = String::from("<trt:GetVideoEncoderConfigurationsResponse><trt:Configurations>");
    for (id, _) in agents(state) {
        body.push_str(&video_encoder_configuration(&id));
    }
    body.push_str("</trt:Configurations></trt:GetVideoEncoderConfigurationsResponse>");
    body
}

/// Resolve a profile token and return a MediaUri carrying the media plane's
/// RTSP URL (a signed, agent-scoped playback token embedded as Basic userinfo,
/// matching `rtsp_url`).
fn stream_uri(
    state: &OnvifState,
    headers: &HeaderMap,
    xml: &str,
) -> Result<String, (String, String)> {
    let profile = profile_token(xml)?;
    resolve_profile(state, &profile)?;
    let media = state.hub.media_config().cloned().unwrap_or_default();
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok());
    let playback = screen_spy_media::mint_playback_token(
        &state.hub.token,
        &profile,
        media.playback_token_ttl_secs,
        screen_spy_common::now_ms() / 1000,
    );
    let uri = screen_spy_media::rtsp_url(
        media.public_rtsp_url.as_deref(),
        &media.rtsp_bind,
        host,
        &profile,
        &playback,
    );
    Ok(media_uri_response("GetStreamUri", &uri))
}

fn snapshot_uri(state: &OnvifState, xml: &str) -> Result<String, (String, String)> {
    let profile = profile_token(xml)?;
    resolve_profile(state, &profile)?;
    let media = state.hub.media_config().cloned().unwrap_or_default();
    let playback = screen_spy_media::mint_playback_token(
        &state.hub.token,
        &profile,
        media.playback_token_ttl_secs,
        screen_spy_common::now_ms() / 1000,
    );
    let uri = screen_spy_media::snapshot_url(media.public_base_url.as_deref(), &profile, &playback);
    Ok(media_uri_response("GetSnapshotUri", &uri))
}

fn profile_token(xml: &str) -> Result<String, (String, String)> {
    let profile = element_text(xml, "ProfileToken").unwrap_or_default();
    if profile.is_empty() {
        return Err(("ter:InvalidArgVal".into(), "missing ProfileToken".into()));
    }
    Ok(profile)
}

/// A profile token must name a connected agent, matching the device model
/// where profiles come from the agent registry.
fn resolve_profile(state: &OnvifState, profile: &str) -> Result<(), (String, String)> {
    if !state.hub.agents.contains_key(profile) {
        return Err((
            "ter:InvalidArgVal".into(),
            format!("unknown profile token: {profile}"),
        ));
    }
    Ok(())
}

fn media_uri_response(operation: &str, uri: &str) -> String {
    format!(
        "<trt:{operation}Response><trt:MediaUri>\
         <tt:Uri>{}</tt:Uri><tt:InvalidAfterConnect>false</tt:InvalidAfterConnect>\
         <tt:InvalidAfterReboot>false</tt:InvalidAfterReboot><tt:Timeout>PT60S</tt:Timeout>\
         </trt:MediaUri></trt:{operation}Response>",
        esc(uri)
    )
}

// ------------------------------------------------------------------ WS-Discovery

fn wsd_envelope(header: &str, body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <env:Envelope xmlns:env=\"{SOAP12}\" xmlns:wsa=\"{WSA}\" xmlns:d=\"{DISCOVERY}\" xmlns:dn=\"{DN}\">\
         <env:Header>{header}</env:Header><env:Body>{body}</env:Body></env:Envelope>"
    )
}

fn hello_xml(state: &OnvifState, message_id: String) -> String {
    let header = format!(
        "<wsa:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Hello</wsa:Action>\
         <wsa:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</wsa:To>\
         <wsa:MessageID>{message_id}</wsa:MessageID>"
    );
    let body = format!(
        "<d:Hello><wsa:EndpointReference><wsa:Address>{}</wsa:Address></wsa:EndpointReference>\
         <d:Types>dn:NetworkVideoTransmitter</d:Types><d:Scopes>{}</d:Scopes>\
         <d:XAddrs>{}{DEVICE_PATH}</d:XAddrs><d:MetadataVersion>1</d:MetadataVersion></d:Hello>",
        state.uuid,
        esc(&state.scopes),
        state.base
    );
    wsd_envelope(&header, &body)
}

fn bye_xml(state: &OnvifState, message_id: String) -> String {
    let header = format!(
        "<wsa:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Bye</wsa:Action>\
         <wsa:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</wsa:To>\
         <wsa:MessageID>{message_id}</wsa:MessageID>"
    );
    let body = format!(
        "<d:Bye><wsa:EndpointReference><wsa:Address>{}</wsa:Address></wsa:EndpointReference>\
         <d:MetadataVersion>1</d:MetadataVersion></d:Bye>",
        state.uuid
    );
    wsd_envelope(&header, &body)
}

fn probe_matches_xml(state: &OnvifState, relates_to: Option<&str>) -> String {
    let relates = relates_to
        .map(|id| format!("<wsa:RelatesTo>{id}</wsa:RelatesTo>"))
        .unwrap_or_default();
    let header = format!(
        "<wsa:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/ProbeMatches</wsa:Action>\
         <wsa:To>http://schemas.xmlsoap.org/ws/2004/08/addressing/role/anonymous</wsa:To>\
         <wsa:MessageID>{}</wsa:MessageID>{}",
        next_message_id(),
        relates
    );
    let body = format!(
        "<d:ProbeMatches><d:ProbeMatch>\
         <wsa:EndpointReference><wsa:Address>{}</wsa:Address></wsa:EndpointReference>\
         <d:Types>dn:NetworkVideoTransmitter</d:Types><d:Scopes>{}</d:Scopes>\
         <d:XAddrs>{}{DEVICE_PATH}</d:XAddrs><d:MetadataVersion>1</d:MetadataVersion>\
         </d:ProbeMatch></d:ProbeMatches>",
        state.uuid,
        esc(&state.scopes),
        state.base
    );
    wsd_envelope(&header, &body)
}

async fn wsd_send(socket: &UdpSocket, message: &str) {
    if let Err(err) = socket
        .send_to(message.as_bytes(), (WSD_GROUP, WSD_PORT))
        .await
    {
        warn!(error = %err, "ws-discovery send failed");
    }
}

async fn wsd_loop(socket: &Arc<UdpSocket>, state: &OnvifState, cancel: &CancellationToken) {
    let mut buf = vec![0u8; 65535];
    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                let _ = socket
                    .send_to(bye_xml(state, next_message_id()).as_bytes(), (WSD_GROUP, WSD_PORT))
                    .await;
                return;
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((len, peer)) = received else { continue };
                let Ok(text) = std::str::from_utf8(&buf[..len]) else { continue };
                // Only answer probes that match the transmitter type; a Scopes
                // or Types filter that excludes us is treated as no match.
                if !text.contains("Probe") || !text.contains("NetworkVideoTransmitter") {
                    continue;
                }
                let relates = element_text(text, "MessageID");
                let reply = probe_matches_xml(state, relates.as_deref());
                let _ = socket.send_to(reply.as_bytes(), peer).await;
            }
        }
    }
}

fn next_message_id() -> String {
    let token = screen_spy_common::new_token(); // 64 lowercase hex chars
    format!(
        "urn:uuid:{}-{}-{}-{}-{}",
        &token[0..8],
        &token[8..12],
        &token[12..16],
        &token[16..20],
        &token[20..32]
    )
}

// ------------------------------------------------------------ minimal XML scan

/// Local name of the element tag (prefix stripped).
fn tag_local(name: &str) -> &str {
    name.rsplit(':').next().unwrap_or(name)
}

/// `(name_start, name_end)` of the first start tag whose local name is `local`,
/// searching from byte offset `from`.
fn find_start_tag(xml: &str, local: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = xml.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'/') | Some(b'!') | Some(b'?') => {
                i += 1;
                continue;
            }
            _ => {}
        }
        let name_start = i + 1;
        let mut j = name_start;
        while j < bytes.len() && !matches!(bytes[j], b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
            j += 1;
        }
        if j == name_start {
            i += 1;
            continue;
        }
        if tag_local(&xml[name_start..j]) == local {
            return Some((name_start, j));
        }
        i = j;
    }
    None
}

/// Local name of the first start tag at or after byte offset `from`.
fn next_start_tag(xml: &str, from: usize) -> Option<(usize, usize)> {
    let bytes = xml.as_bytes();
    let mut i = from;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'/') | Some(b'!') | Some(b'?') => {
                i += 1;
                continue;
            }
            _ => {}
        }
        let name_start = i + 1;
        let mut j = name_start;
        while j < bytes.len() && !matches!(bytes[j], b'>' | b'/' | b' ' | b'\t' | b'\r' | b'\n') {
            j += 1;
        }
        return Some((name_start, j));
    }
    None
}

/// Local name of the operation element: the first element inside `<Body>`.
fn operation_name(xml: &str) -> Option<String> {
    let (_, body_end) = find_start_tag(xml, "Body", 0)?;
    let (name_start, name_end) = next_start_tag(xml, body_end)?;
    Some(tag_local(&xml[name_start..name_end]).to_string())
}

/// Text content of the first element with local name `local` (leaf elements).
fn element_text(xml: &str, local: &str) -> Option<String> {
    let (_, name_end) = find_start_tag(xml, local, 0)?;
    let bytes = xml.as_bytes();
    let mut gt = name_end;
    while gt < bytes.len() && bytes[gt] != b'>' {
        gt += 1;
    }
    if gt >= bytes.len() {
        return None;
    }
    if bytes[gt - 1] == b'/' {
        return Some(String::new());
    }
    let mut end = gt + 1;
    while end < bytes.len() && bytes[end] != b'<' {
        end += 1;
    }
    Some(unesc(xml[gt + 1..end].trim()))
}

/// Attribute value (unqualified name `attr_local`) of the first element with
/// local name `local`.
fn element_attr(xml: &str, local: &str, attr_local: &str) -> Option<String> {
    let (_, name_end) = find_start_tag(xml, local, 0)?;
    let bytes = xml.as_bytes();
    let mut gt = name_end;
    while gt < bytes.len() && bytes[gt] != b'>' {
        gt += 1;
    }
    if gt >= bytes.len() {
        return None;
    }
    let region = &xml[name_end..gt];
    let bytes = region.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let tok_start = i;
        while i < bytes.len() && !matches!(bytes[i], b'=' | b' ' | b'\t' | b'\r' | b'\n') {
            i += 1;
        }
        if tok_start == i {
            break;
        }
        let tok_local = tag_local(&region[tok_start..i]);
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let quote = *bytes.get(i)?;
        let (value, next) = if quote == b'"' || quote == b'\'' {
            let start = i + 1;
            let mut j = start;
            while j < bytes.len() && bytes[j] != quote {
                j += 1;
            }
            (&region[start..j], j + 1)
        } else {
            let start = i;
            let mut j = start;
            while j < bytes.len() && !bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            (&region[start..j], j)
        };
        if tok_local == attr_local {
            return Some(unesc(value));
        }
        i = next;
    }
    None
}

// ------------------------------------------------------------------------ MD5

const MD5_S: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9,
    14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10, 15,
    21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

const MD5_K: [u32; 64] = [
    0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
    0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
    0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
    0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
    0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
    0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
    0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
    0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
];

/// RFC 1321 MD5, lowercase hex. Kept local so HTTP Digest needs no dependency
/// beyond sha1 (already in the tree).
fn md5_hex(input: impl AsRef<[u8]>) -> String {
    let message = input.as_ref();
    let bit_len = (message.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(message.len() + 72);
    padded.extend_from_slice(message);
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    for chunk in padded.chunks(64) {
        let mut m = [0u32; 16];
        for (i, word) in m.iter_mut().enumerate() {
            *word = u32::from_le_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i / 16 {
                0 => ((b & c) | ((!b) & d), i),
                1 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                2 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(MD5_K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(MD5_S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = Vec::with_capacity(16);
    for word in [a0, b0, c0, d0] {
        out.extend_from_slice(&word.to_le_bytes());
    }
    hex(&out)
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn test_router(hub: Arc<Hub>) -> Router {
    build_router(OnvifState {
        hub,
        base: "http://127.0.0.1:8080".to_string(),
        uuid: device_uuid("127.0.0.1:8080", "test-host"),
        scopes: discovery_scopes(),
    })
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) mod tests {
    use super::*;

    #[cfg_attr(test, test)]
    fn md5_matches_rfc1321_vectors() {
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(md5_hex("abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            md5_hex("The quick brown fox jumps over the lazy dog"),
            "9e107d9d372bb6826bd81d3542a419d6"
        );
    }

    #[cfg_attr(test, test)]
    fn xml_scan_finds_prefixed_elements_and_attrs() {
        let xml = r#"<env:Envelope xmlns:env="x"><env:Body>
            <trt:GetStreamUri><trt:ProfileToken>cam</trt:ProfileToken></trt:GetStreamUri>
            <wsse:Password Type="http://x#PasswordDigest">abc</wsse:Password>
            </env:Body></env:Envelope>"#;
        assert_eq!(operation_name(xml).as_deref(), Some("GetStreamUri"));
        assert_eq!(element_text(xml, "ProfileToken").as_deref(), Some("cam"));
        assert_eq!(
            element_attr(xml, "Password", "Type").as_deref(),
            Some("http://x#PasswordDigest")
        );
        assert_eq!(element_text(xml, "Missing"), None);
    }

    #[cfg_attr(test, test)]
    fn password_digest_verifies_and_rejects() {
        // Digest = base64(sha1(base64(nonce) || created || password)).
        let nonce = BASE64.encode("nonce-bytes");
        let created = "2026-11-28T12:00:00Z";
        let mut hasher = Sha1::new();
        hasher.update(b"nonce-bytes");
        hasher.update(created.as_bytes());
        hasher.update(b"secret");
        let digest = BASE64.encode(hasher.finalize());
        assert!(verify_password_digest(&nonce, created, "secret", &digest));
        assert!(!verify_password_digest(&nonce, created, "wrong", &digest));
        assert!(!verify_password_digest(
            "!!not-b64!!",
            created,
            "secret",
            &digest
        ));
    }

    #[cfg_attr(test, test)]
    fn basic_and_digest_verify() {
        let basic = BASE64.encode("cam:secret");
        assert!(verify_basic("secret", &basic));
        assert!(!verify_basic("wrong", &basic));
        assert!(!verify_basic("secret", &BASE64.encode("cam:wrong")));

        // A digest response computed with the same MD5 core we already tested.
        let nonce = "n";
        let realm = "screen-spy";
        let uri = "/onvif/media_service";
        let username = "cam";
        let ha1 = md5_hex(format!("{username}:{realm}:secret"));
        let ha2 = md5_hex(format!("POST:{uri}"));
        let response = md5_hex(format!("{ha1}:{nonce}:{ha2}"));
        let header = format!(
            "username=\"{username}\", realm=\"{realm}\", nonce=\"{nonce}\", uri=\"{uri}\", \
             response=\"{response}\""
        );
        assert!(verify_digest("secret", "POST", &header));
        let bad = header.replace(&response, "deadbeef");
        assert!(!verify_digest("secret", "POST", &bad));
    }

    #[cfg_attr(test, test)]
    fn device_uuid_is_stable_and_not_token_derived() {
        let uuid = device_uuid("0.0.0.0:8080", "spy-host");
        assert!(uuid.starts_with("urn:uuid:"));
        // Stable across restarts for the same bind and hostname (the function
        // takes no token, so two servers with different tokens share it).
        assert_eq!(uuid, device_uuid("0.0.0.0:8080", "spy-host"));
        // Varies with the bind or hostname, not with any secret material.
        assert_ne!(uuid, device_uuid("192.168.1.10:8080", "spy-host"));
        assert_ne!(uuid, device_uuid("0.0.0.0:8080", "other-host"));
        // It is not the SHA1 of the token.
        let token_digest = format_uuid(Sha1::digest(b"secret-token").as_slice());
        assert_ne!(uuid, token_digest);
    }

    #[cfg_attr(test, test)]
    fn ws_discovery_xml_is_well_formed() {
        let state = OnvifState {
            hub: Arc::new(Hub::new("secret".into())),
            base: "http://spy.lan:8080".to_string(),
            uuid: device_uuid("127.0.0.1:8080", "test-host"),
            scopes: discovery_scopes(),
        };
        // ProbeMatches and Hello advertise the device type and scopes; Bye
        // carries only the endpoint reference and metadata version.
        let pm = probe_matches_xml(&state, Some("uuid:probe-id"));
        assert!(pm.contains("<d:ProbeMatches>"));
        assert!(pm.contains("<d:ProbeMatch>"));
        assert!(pm.contains("dn:NetworkVideoTransmitter"));
        assert!(pm.contains("onvif://www.onvif.org/Profile/S"));
        assert!(pm.contains(state.base.as_str()));
        assert!(pm.contains("<wsa:RelatesTo>uuid:probe-id</wsa:RelatesTo>"));

        let hello = hello_xml(&state, next_message_id());
        assert!(hello.contains("<d:Hello>"));
        assert!(hello.contains("dn:NetworkVideoTransmitter"));
        assert!(hello.contains("onvif://www.onvif.org/Profile/S"));
        assert!(hello.contains(state.base.as_str()));

        let bye = bye_xml(&state, next_message_id());
        assert!(bye.contains("<d:Bye>"));
        assert!(bye.contains(state.uuid.as_str()));
        assert!(!bye.contains("dn:NetworkVideoTransmitter"));
    }

    #[cfg(feature = "test-support")]
    pub(crate) fn cases() -> Vec<(&'static str, fn())> {
        vec![
            ("md5_matches_rfc1321_vectors", md5_matches_rfc1321_vectors),
            (
                "xml_scan_finds_prefixed_elements_and_attrs",
                xml_scan_finds_prefixed_elements_and_attrs,
            ),
            (
                "password_digest_verifies_and_rejects",
                password_digest_verifies_and_rejects,
            ),
            ("basic_and_digest_verify", basic_and_digest_verify),
            (
                "device_uuid_is_stable_and_not_token_derived",
                device_uuid_is_stable_and_not_token_derived,
            ),
            (
                "ws_discovery_xml_is_well_formed",
                ws_discovery_xml_is_well_formed,
            ),
        ]
    }
}
