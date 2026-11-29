//! RTSP **egress server** — serve a live stream to RTSP players (VLC, ffmpeg).
//!
//! The serving counterpart to the client-pull [ingest handler](super::RtspHandler):
//! [`RtspServer`] accepts TCP connections, runs the
//! `OPTIONS → DESCRIBE → SETUP → PLAY → TEARDOWN` state machine, and streams the
//! requested stream's H.264/H.265 video and (when the publisher sent one) its
//! AAC audio track as RTP, over either the TCP-interleaved transport (RFC 2326
//! §10.12) or UDP, reusing the shared
//! [`RtpPacketizer`](crate::protocol::rtp::RtpPacketizer) and
//! [`AacPacketizer`](crate::protocol::rtp::AacPacketizer).
//!
//! The stream is selected from the request URI's `/app/stream` path. The SDP
//! advertises video as `streamid=0` and audio (AAC, RFC 3640 AAC-hbr) as
//! `streamid=1`; `SETUP` distinguishes the two from the URI's `trackID=` /
//! `streamid=` parameter.

use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, UdpSocket};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;

use super::message::{InterleavedFrame, RtspRequest};
use super::sdp::Sdp;
use crate::auth::{Credentials, EgressGate};
use crate::bus::PlaybackRegistry;
use crate::inbound::IngestContext;
use crate::protocol::rtp::{
    AacDepacketizer, AacPacketizer, AccessUnit, DepacketizeError, H264Depacketizer,
    H265Depacketizer, RtpHeader, RtpPacketizer,
};
use crate::{CodecId, MediaFrame, Result, StreamKey};

/// After this many consecutive RTP packets fail to depacketize, the ingest is
/// treated as a codec/format mismatch and the connection is dropped — instead of
/// flooding the log and feeding garbage forever.
const MAX_CONSECUTIVE_DEPACK_FAILURES: u32 = 64;

/// Publish one depacketized video access unit, synthesizing the out-of-band
/// **CONFIG** frame that container packagers (HLS/DASH fMP4 & MPEG-TS) need.
///
/// RTP delivers parameter sets (SPS/PPS for H.264, VPS/SPS/PPS for H.265) only
/// in-band, prepended to each IDR access unit. An RTSP *player* recovers them
/// from the bitstream, but a fMP4/TS muxer must build its init segment from a
/// dedicated `FrameFlags::CONFIG` access unit (see `PackagerCore::ensure_init`)
/// — without one, no init segment is produced and browser HLS/DASH preview
/// never starts. So on every keyframe we extract the parameter sets and emit a
/// CONFIG frame first; the bus caches it for late-joining packagers/subscribers.
fn publish_au(
    session: &crate::inbound::PublishSession,
    codec: CodecId,
    au: AccessUnit,
    sdp_config: &Option<bytes::Bytes>,
) -> Result<()> {
    let pts = (au.timestamp / 90) as i64; // 90 kHz → ms
    if au.keyframe {
        // Prefer parameter sets carried in-band on this IDR; otherwise fall back
        // to the SDP `sprop-*` sets. Emitting the CONFIG *inline before each
        // keyframe* (not just once at RECORD) is what lets a late-subscribing
        // packager — which joins after RECORD and replays nothing — build its
        // init segment from the first keyframe it sees, mirroring RTMP/MPEG-TS.
        let cfg =
            crate::codec::dispatch::parameter_sets(codec, &au.data).or_else(|| sdp_config.clone());
        if let Some(params) = cfg {
            let mut frame = MediaFrame::new_video(pts, pts, params, codec, true);
            frame.flags |= crate::FrameFlags::CONFIG;
            session.publish_frame(frame)?;
        }
    }
    let mf = MediaFrame::new_video(pts, pts, au.data, codec, au.keyframe);
    session.publish_frame(mf)?;
    Ok(())
}

/// Publish a video CONFIG frame carrying `annexb` parameter sets (SPS/PPS, plus
/// VPS for H.265). Sent once at `RECORD` from the `ANNOUNCE` SDP's `sprop-*`
/// fields so the bus caches a decoder config for fMP4/TS packagers (HLS/DASH)
/// even when the encoder never repeats parameter sets in-band.
fn publish_config(
    session: &crate::inbound::PublishSession,
    codec: CodecId,
    annexb: bytes::Bytes,
) -> Result<()> {
    let mut cfg = MediaFrame::new_video(0, 0, annexb, codec, true);
    cfg.flags |= crate::FrameFlags::CONFIG;
    session.publish_frame(cfg)?;
    Ok(())
}

/// Publish an AAC CONFIG frame carrying the raw AudioSpecificConfig from the
/// publisher's SDP `config=` parameter. The bus caches it so MPEG-TS/HLS can
/// ADTS-wrap the raw access units that follow (and RTSP players can be told an
/// audio track exists).
fn publish_audio_config(session: &crate::inbound::PublishSession, asc: bytes::Bytes) -> Result<()> {
    let mut cfg = MediaFrame::new_audio(0, asc, CodecId::AAC);
    cfg.flags |= crate::FrameFlags::CONFIG;
    session.publish_frame(cfg)?;
    Ok(())
}

/// The AAC parameters a publisher announced in its `ANNOUNCE` SDP.
#[derive(Debug, Clone)]
struct AacParams {
    /// Raw AudioSpecificConfig from `a=fmtp config=`, when the SDP carried one.
    config: Option<bytes::Bytes>,
    /// RTP clock rate — the AAC sample rate (e.g. 48000).
    clock_rate: u32,
    /// AAC-hbr AU-header field widths from the SDP `fmtp`.
    size_length: u8,
    index_length: u8,
}

impl AacParams {
    /// Extract the AAC parameters from an `ANNOUNCE` SDP, or `None` when the
    /// publisher did not announce an AAC audio track.
    fn from_sdp(sdp: &Sdp) -> Option<Self> {
        if !sdp.has_aac_audio() {
            return None;
        }
        let (size_length, index_length) = sdp.audio_aac_lengths();
        Some(Self {
            config: sdp.audio_config(),
            clock_rate: sdp.audio_clock_rate().unwrap_or(48_000),
            size_length,
            index_length,
        })
    }
}

/// Per-session AAC ingest state: the depacketizer, the RTP-timestamp
/// normalizer, and the negotiated interleaved channel (used on TCP transport).
struct AacIngest {
    channel: u8,
    depack: AacDepacketizer,
    clock: RtpClock,
}

impl AacIngest {
    fn new(channel: u8, params: &AacParams) -> Self {
        Self {
            channel,
            depack: AacDepacketizer::with_lengths(params.size_length, params.index_length),
            clock: RtpClock::new(params.clock_rate),
        }
    }

    /// Depacketize one RTP audio payload (reassembling fragments) and publish
    /// every completed access unit.
    fn push(
        &mut self,
        session: &crate::inbound::PublishSession,
        payload: &[u8],
        marker: bool,
        timestamp: u32,
        sequence: u16,
    ) -> Result<()> {
        let aus = match self
            .depack
            .push_packet(payload, marker, timestamp, sequence)
        {
            Ok(aus) => aus,
            Err(e) => {
                // A malformed audio payload must not take the video down.
                debug!(?e, "rtsp ingest: AAC depacketize skip");
                return Ok(());
            }
        };
        if aus.is_empty() {
            return Ok(());
        }
        let pts = self.clock.timestamp_ms(timestamp);
        for au in aus {
            session.publish_frame(MediaFrame::new_audio(pts, au, CodecId::AAC))?;
        }
        Ok(())
    }
}

/// Converts RTP audio timestamps (in the SDP clock rate) into monotonic
/// millisecond presentation timestamps.
///
/// RTP timestamps start at an arbitrary offset and wrap at 32 bits. This
/// normalizes the first packet to 0 ms, unwraps the counter, and clamps the
/// result so a reordered or duplicate packet can never move PTS backwards.
struct RtpClock {
    clock: u32,
    started: bool,
    last_raw: u32,
    /// Samples elapsed since the first packet.
    elapsed: u64,
    last_ms: i64,
}

impl RtpClock {
    fn new(clock: u32) -> Self {
        Self {
            clock: clock.max(1),
            started: false,
            last_raw: 0,
            elapsed: 0,
            last_ms: 0,
        }
    }

    fn timestamp_ms(&mut self, raw: u32) -> i64 {
        if !self.started {
            self.started = true;
            self.last_raw = raw;
        } else {
            // Signed wrapping difference: positive for forward progress
            // (including a 32-bit wrap), negative for a reordered/duplicate packet.
            let delta = raw.wrapping_sub(self.last_raw) as i32;
            if delta >= 0 {
                self.elapsed = self.elapsed.wrapping_add(delta as u64);
                self.last_raw = raw;
            }
        }
        let ms = (self.elapsed as u128 * 1000 / self.clock as u128) as i64;
        if ms > self.last_ms {
            self.last_ms = ms;
        }
        self.last_ms
    }
}

/// Video depacketizer chosen from the publisher's announced codec. H.264 and
/// H.265 share the same RTP push API and `AccessUnit` shape, so the ingest loop
/// is codec-agnostic past this enum.
enum VideoDepack {
    H264(H264Depacketizer),
    H265(H265Depacketizer),
}

impl VideoDepack {
    fn new(codec: CodecId) -> Self {
        match codec {
            CodecId::H265 => VideoDepack::H265(H265Depacketizer::new()),
            _ => VideoDepack::H264(H264Depacketizer::new()),
        }
    }
    fn codec(&self) -> CodecId {
        match self {
            VideoDepack::H264(_) => CodecId::H264,
            VideoDepack::H265(_) => CodecId::H265,
        }
    }
    fn push(
        &mut self,
        payload: &[u8],
        marker: bool,
        timestamp: u32,
        sequence: u16,
    ) -> std::result::Result<Option<AccessUnit>, DepacketizeError> {
        match self {
            VideoDepack::H264(d) => d.push(payload, marker, timestamp, sequence),
            VideoDepack::H265(d) => d.push(payload, marker, timestamp, sequence),
        }
    }
}

/// The video codec announced in an `ANNOUNCE` SDP body (defaults to H.264).
fn video_codec_from_sdp(body: &[u8]) -> CodecId {
    let sdp = Sdp::parse(&String::from_utf8_lossy(body));
    let enc = sdp
        .media
        .iter()
        .find(|m| m.media == "video")
        .and_then(|m| m.encoding.as_deref())
        .map(|e| e.to_ascii_uppercase());
    match enc.as_deref() {
        Some("H265") | Some("HEVC") => CodecId::H265,
        _ => CodecId::H264,
    }
}

/// A negotiated UDP media transport for one RTSP session: our bound RTP socket
/// and the player/publisher's RTP address (`peer ip : client_port`).
struct UdpMedia {
    rtp: Arc<UdpSocket>,
    client_rtp: SocketAddr,
    server_rtp_port: u16,
}

/// Parse `client_port=A-B` from a SETUP `Transport` header.
fn parse_client_ports(transport: &str) -> Option<(u16, u16)> {
    let v = transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("client_port="))?;
    let (a, b) = v.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

/// A unified RTSP **server**: serves players (`OPTIONS/DESCRIBE/SETUP/PLAY`) and
/// ingests publishers (`ANNOUNCE/SETUP/RECORD`) on one TCP port, mirroring a
/// real RTSP server (e.g. MediaMTX). Stream is selected by the request URI's
/// `/app/stream` path.
pub struct RtspServer {
    playback: Arc<dyn PlaybackRegistry>,
    ingest: IngestContext,
    bind: SocketAddr,
    /// Egress gate (per-app toggle + play token). `None` = open playback.
    gate: Option<EgressGate>,
    tls: Option<Arc<rustls::ServerConfig>>,
}

impl RtspServer {
    /// Serve streams from `playback` and ingest publishers via `ingest`,
    /// listening on `bind`.
    pub fn new(
        playback: Arc<dyn PlaybackRegistry>,
        ingest: IngestContext,
        bind: SocketAddr,
    ) -> Self {
        Self {
            playback,
            ingest,
            bind,
            gate: None,
            tls: None,
        }
    }

    /// Gate playback (egress) requests through `gate` (per-app toggle + token).
    pub fn with_gate(mut self, gate: EgressGate) -> Self {
        self.gate = Some(gate);
        self
    }

    /// Serve **RTSPS** (RTSP over TLS) instead of plaintext RTSP on this port.
    /// The TLS handshake is always attempted first; plaintext RTSP bytes on the
    /// port are refused rather than silently downgraded.
    pub fn with_tls(mut self, config: Arc<rustls::ServerConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    /// Accept and serve RTSP connections until `shutdown` fires.
    pub async fn run(self, shutdown: CancellationToken) -> Result<()> {
        let listener = TcpListener::bind(self.bind).await?;
        let scheme = if self.tls.is_some() { "rtsps" } else { "rtsp" };
        let tls = self.tls.clone();
        info!(bind = %self.bind, %scheme, "rtsp server listening");
        loop {
            tokio::select! {
                _ = shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    let (sock, peer) = match accepted {
                        Ok(v) => v,
                        Err(e) => { warn!(error = %e, "rtsp accept failed"); continue; }
                    };
                    let playback = Arc::clone(&self.playback);
                    let ingest = self.ingest.clone();
                    let gate = self.gate.clone();
                    let shutdown = shutdown.clone();
                    let tls = tls.clone();
                    tokio::spawn(async move {
                        match tls {
                            Some(config) => {
                                let acceptor = tokio_rustls::TlsAcceptor::from(config);
                                match acceptor.accept(sock).await {
                                    Ok(tls) => {
                                        if let Err(e) =
                                            serve_connection(tls, peer, playback, ingest, gate, shutdown)
                                                .await
                                        {
                                            debug!(%peer, error = %e, "rtsps connection ended");
                                        }
                                    }
                                    Err(e) => debug!(%peer, error = %e, "rtsps handshake failed"),
                                }
                            }
                            None => {
                                if let Err(e) =
                                    serve_connection(sock, peer, playback, ingest, gate, shutdown)
                                        .await
                                {
                                    debug!(%peer, error = %e, "rtsp connection ended");
                                }
                            }
                        }
                    });
                }
            }
        }
        Ok(())
    }
}

/// The `token` query parameter from an RTSP URI, if present.
fn uri_token(uri: &str) -> Option<String> {
    crate::auth::token_from_query(uri)
}

/// Extract the egress token from an RTSP player request (DESCRIBE, SETUP, or
/// PLAY): prefer the `Authorization: Basic` header (the password is the token;
/// a client that sends only a user — empty password — has its user accepted as
/// the token), then fall back to the `?token=` query parameter so the
/// documented URL fallback keeps working.
fn egress_token(req: &RtspRequest) -> Option<String> {
    basic_auth_token(&req.headers).or_else(|| uri_token(&req.uri))
}

/// Consult the egress gate for a player request. One shared check for
/// DESCRIBE/SETUP/PLAY: the token is drawn from the same Basic/`?token=`
/// sources regardless of method, and the gate is skipped entirely when none is
/// installed (open playback).
async fn player_allowed(
    gate: &Option<EgressGate>,
    key: &StreamKey,
    req: &RtspRequest,
    peer: Option<SocketAddr>,
) -> bool {
    match gate.as_ref() {
        Some(g) => g(key.clone(), egress_token(req), peer).await,
        None => true,
    }
}

/// Decode an `Authorization: Basic <base64(user:pass)>` header into the token it
/// carries. The password is the token; when the password is empty the user is
/// the token (some clients put the credential in the username field only). A
/// bare value with no `:` is also accepted as the token.
fn basic_auth_token(headers: &[(String, String)]) -> Option<String> {
    let value = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_, value)| value.as_str())?;
    let (scheme, encoded) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("basic") {
        return None;
    }
    let decoded = BASE64.decode(encoded.trim()).ok()?;
    let text = String::from_utf8(decoded).ok()?;
    let token = match text.split_once(':') {
        Some((_, pass)) if !pass.is_empty() => pass.to_string(),
        Some((user, _)) => user.to_string(),
        None => text.clone(),
    };
    (!token.is_empty()).then_some(token)
}

/// The RTP payload type advertised for H.264 (must match the SDP `rtpmap`).
const PT_H264: u8 = 96;
/// The RTP payload type advertised for AAC (must match the SDP `rtpmap`).
const PT_AAC: u8 = 97;
/// The default interleaved channel for video RTP (RTCP would be channel 1).
const RTP_CHANNEL: u8 = 0;
/// The default interleaved channel for audio RTP (RTCP would be channel 3).
const AUDIO_CHANNEL: u8 = 2;
/// The video RTP synchronization source.
const SSRC_VIDEO: u32 = 0x5254_5350;
/// The audio RTP synchronization source (distinct from [`SSRC_VIDEO`]).
const SSRC_AUDIO: u32 = 0x5254_5341;

/// The two RTP transports a session may negotiate. A session uses exactly one
/// for every track; mixing is refused at `SETUP` rather than silently dropping a
/// track on `PLAY`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransportKind {
    Tcp,
    Udp,
}

/// The AAC track an egress session can advertise and serve: the raw
/// AudioSpecificConfig carried by the SDP `config=` parameter plus the sample
/// rate / channel count decoded from it.
#[derive(Debug, Clone)]
struct AacTrack {
    sample_rate: u32,
    channels: u8,
    asc: bytes::Bytes,
}

/// Read the stream's cached audio CONFIG (a raw AudioSpecificConfig) and derive
/// the AAC track parameters, or `None` when no AAC config has been cached.
/// Audio is advertised only for a cached [`CodecId::AAC`] config.
fn aac_track(handle: &crate::bus::StreamHandle) -> Option<AacTrack> {
    let cfg = handle.cached_configs().1?;
    if cfg.codec != CodecId::AAC || cfg.data.len() < 2 {
        return None;
    }
    let asc = &cfg.data;
    // AudioSpecificConfig: 5-bit object type, 4-bit sampling-frequency index,
    // 4-bit channel configuration.
    let freq_index = ((asc[0] & 0x07) << 1) | (asc[1] >> 7);
    let channels = (asc[1] >> 3) & 0x0F;
    let sample_rate = match freq_index {
        0 => 96_000,
        1 => 88_200,
        2 => 64_000,
        3 => 48_000,
        4 => 44_100,
        5 => 32_000,
        6 => 24_000,
        7 => 22_050,
        8 => 16_000,
        9 => 12_000,
        10 => 11_025,
        11 => 8_000,
        12 => 7_350,
        _ => 48_000,
    };
    Some(AacTrack {
        sample_rate,
        channels: if channels == 0 { 2 } else { channels },
        asc: cfg.data.clone(),
    })
}

/// Strip an ADTS header (7 bytes, or 9 when a CRC follows) from an AAC frame,
/// detecting the 12-bit `0xFFF` syncword. A frame that is already raw (no
/// syncword) is returned unchanged; a truncated ADTS frame yields an empty
/// slice rather than panicking.
fn strip_adts(data: &[u8]) -> &[u8] {
    if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xF0) == 0xF0 {
        if data.len() < 7 {
            return &[]; // truncated ADTS; drop rather than emit a bare header
        }
        // protection_absent (bit 0 of byte 1): 0 means a 2-byte CRC follows.
        let header = if data[1] & 0x01 == 0 { 9 } else { 7 };
        data.get(header..).unwrap_or(&[])
    } else {
        data
    }
}

/// Lowercase hex, used for the SDP AAC `config=` parameter.
fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// The track selected by an RTSP URI's `streamid=` / `trackID=` parameter: `1`
/// = audio, anything else (or absent) = video.
fn track_id_from_uri(uri: &str) -> u8 {
    let lower = uri.to_ascii_lowercase();
    for key in ["streamid=", "trackid="] {
        if let Some(pos) = lower.find(key) {
            let rest = &uri[pos + key.len()..];
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(id) = digits.parse() {
                return id;
            }
        }
    }
    0
}

/// Parse `interleaved=a-b` from a SETUP `Transport` header.
fn parse_interleaved(transport: &str) -> Option<(u8, u8)> {
    let v = transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("interleaved="))?;
    let (a, b) = v.split_once('-')?;
    Some((a.trim().parse().ok()?, b.trim().parse().ok()?))
}

async fn serve_connection<S>(
    mut sock: S,
    peer_addr: SocketAddr,
    playback: Arc<dyn PlaybackRegistry>,
    ingest: IngestContext,
    gate: Option<EgressGate>,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let mut buf = Vec::with_capacity(2048);
    // A distinct session id per connection (a real server tracks state per id).
    let session = new_session_id();
    // Set by ANNOUNCE: this connection is a publisher; RECORD will ingest it.
    let mut announce_key: Option<StreamKey> = None;
    // Video codec from the ANNOUNCE SDP (H.264 unless it says H.265/HEVC).
    let mut announce_codec = CodecId::H264;
    // Out-of-band parameter sets from the ANNOUNCE SDP's `sprop-*` fields, used
    // to seed the decoder config (CONFIG frame) at RECORD.
    let mut announce_config: Option<bytes::Bytes> = None;
    // AAC parameters (AudioSpecificConfig, clock rate, AU-header widths) from
    // the ANNOUNCE SDP, used to seed the audio CONFIG frame and depacketize the
    // publisher's RTP audio.
    let mut announce_audio: Option<AacParams> = None;
    // The TCP peer: its IP is the UDP media destination when UDP is negotiated,
    // and the player address handed to the egress gate for token IP-binding.
    let peer = Some(peer_addr);
    let peer_ip = Some(peer_addr.ip());
    // Per-track transports negotiated by SETUP and consumed by PLAY/RECORD.
    // Video defaults to interleaved channel 0, audio to channel 2.
    let mut video_udp: Option<UdpMedia> = None;
    let mut audio_udp: Option<UdpMedia> = None;
    let mut video_tcp_channel: u8 = RTP_CHANNEL;
    let mut audio_tcp_channel: u8 = AUDIO_CHANNEL;
    // Set once the client SETUPs the audio track.
    let mut audio_setup = false;
    // The one transport choice for the session; a mixed request is refused.
    let mut setup_kind: Option<TransportKind> = None;
    loop {
        let Some((req, body)) = read_request(&mut sock, &mut buf).await? else {
            return Ok(()); // peer closed
        };
        let key = stream_key_from_uri(&req.uri);
        match req.method.as_str() {
            "OPTIONS" => {
                sock.write_all(options_response(req.cseq).as_bytes())
                    .await?
            }
            // ── Publisher (ingest) path: ANNOUNCE → SETUP → RECORD ──
            "ANNOUNCE" => match &key {
                Some(k) => {
                    announce_key = Some(k.clone());
                    let sdp = Sdp::parse(&String::from_utf8_lossy(&body));
                    announce_codec = video_codec_from_sdp(&body);
                    announce_config = sdp.video_config_annexb();
                    announce_audio = AacParams::from_sdp(&sdp);
                    sock.write_all(simple_ok(req.cseq, &session).as_bytes())
                        .await?;
                }
                None => sock.write_all(not_found(req.cseq).as_bytes()).await?,
            },
            "RECORD" => match announce_key.take().or_else(|| key.clone()) {
                Some(k) => {
                    sock.write_all(simple_ok(req.cseq, &session).as_bytes())
                        .await?;
                    // Admission tags `proto=rtsp` so the per-app RTSP ingress
                    // toggle / publish token are enforced; token rides the URI.
                    let mut creds = Credentials::default();
                    creds.params.push(("proto".into(), "rtsp".into()));
                    creds.token = uri_token(&req.uri);
                    // Carry the peer so admission can bind a signed publish token
                    // to the publisher's IP when the app enables it.
                    creds.addr = peer;
                    let sess = ingest.open_publish_checked(k.clone(), &creds).await?;
                    // Seed the decoder config from the ANNOUNCE SDP so HLS/DASH
                    // packagers can build an init segment immediately, before the
                    // first keyframe (encoders rarely repeat parameter sets
                    // in-band over RTP). In-band sets, when present, still flow
                    // through `publish_au` as additional CONFIG frames.
                    // Decoder config from the ANNOUNCE SDP's `sprop-*` fields, if
                    // present. Seeded into the bus cache now and re-emitted inline
                    // before each keyframe (see `publish_au`) so packagers that
                    // subscribe after RECORD still get it.
                    let config = announce_config.take();
                    if let Some(cfg) = &config {
                        publish_config(&sess, announce_codec, cfg.clone())?;
                    }
                    // Seed the AAC decoder config from the ANNOUNCE SDP before
                    // any audio AU flows; MPEG-TS then ADTS-wraps each raw AU.
                    let audio_params = announce_audio.take();
                    if let Some(params) = &audio_params {
                        match &params.config {
                            Some(asc) => publish_audio_config(&sess, asc.clone())?,
                            None => warn!(
                                stream = %k,
                                "rtsp ingest: AAC announced without SDP config=; \
                                 audio will be sent raw (no ADTS framing)"
                            ),
                        }
                    }
                    // The audio transport is only meaningful once the publisher
                    // SETUP the audio track.
                    let audio_tcp = if audio_setup {
                        audio_params.clone()
                    } else {
                        None
                    };
                    let audio_udp_cfg = audio_udp.take().zip(audio_params);
                    match video_udp.take() {
                        Some(u) => {
                            info!(stream = %k, codec = ?announce_codec, audio = audio_udp_cfg.is_some(), "rtsp ingest (RECORD/UDP) started");
                            return record_udp(
                                sock,
                                sess,
                                u,
                                announce_codec,
                                config,
                                audio_udp_cfg,
                                shutdown,
                            )
                            .await;
                        }
                        None => {
                            let audio = audio_tcp.map(|p| (audio_tcp_channel, p));
                            info!(stream = %k, codec = ?announce_codec, audio = audio.is_some(), "rtsp ingest (RECORD/TCP) started");
                            return record(
                                sock,
                                sess,
                                buf,
                                announce_codec,
                                config,
                                audio,
                                shutdown,
                            )
                            .await;
                        }
                    }
                }
                None => sock.write_all(not_found(req.cseq).as_bytes()).await?,
            },
            // ── Player (egress) path: DESCRIBE → SETUP → PLAY ──
            "DESCRIBE" => {
                let Some(k) = key.as_ref() else {
                    sock.write_all(not_found(req.cseq).as_bytes()).await?;
                    continue;
                };
                // The SDP discloses tracks/codecs/layout, so gate DESCRIBE
                // itself rather than only PLAY. A rejected DESCRIBE returns 401
                // with an empty body (no `v=`/`m=` lines). Authorize *before*
                // resolving the stream so 401-vs-404 cannot be used to probe
                // which streams exist.
                if !player_allowed(&gate, k, &req, peer).await {
                    sock.write_all(unauthorized(req.cseq).as_bytes()).await?;
                    continue;
                }
                let Ok(handle) = playback.get_stream(k) else {
                    sock.write_all(not_found(req.cseq).as_bytes()).await?;
                    continue;
                };
                // Advertise the stream's real codec (H.264 or H.265) so the
                // player decodes it correctly, plus an AAC track when the
                // publisher's cached config is present.
                let codec = stream_video_codec(&handle);
                let audio = aac_track(&handle);
                let sdp = build_sdp(codec, audio.as_ref());
                sock.write_all(describe_response(req.cseq, &req.uri, &sdp).as_bytes())
                    .await?;
            }
            "SETUP" => {
                // Publisher SETUP (after ANNOUNCE) is ingress and is authorized
                // at RECORD; player SETUP is egress and gated here.
                if announce_key.is_none() {
                    if let Some(k) = key.as_ref() {
                        if !player_allowed(&gate, k, &req, peer).await {
                            sock.write_all(unauthorized(req.cseq).as_bytes()).await?;
                            continue;
                        }
                    }
                }
                // The URI's track parameter selects video (0/absent) or audio (1).
                let track = track_id_from_uri(&req.uri);
                // Audio may only be SETUP when it was advertised. A publisher
                // (after ANNOUNCE) is offering what its own SDP announced, so
                // accept based on that — the stream is not in the playback
                // registry until RECORD. A player is served audio only when the
                // stream has a cached AAC config; refuse it otherwise rather
                // than serving an empty track.
                if track == 1 {
                    let advertised = if announce_key.is_some() {
                        announce_audio.is_some()
                    } else {
                        key.as_ref()
                            .and_then(|k| playback.get_stream(k).ok())
                            .and_then(|h| aac_track(&h))
                            .is_some()
                    };
                    if !advertised {
                        sock.write_all(not_found(req.cseq).as_bytes()).await?;
                        continue;
                    }
                }
                let transport = req
                    .headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case("transport"))
                    .map(|(_, v)| v.as_str())
                    .unwrap_or("");
                let is_tcp = transport.is_empty()
                    || transport.contains("TCP")
                    || transport.contains("interleaved");
                let kind = if is_tcp {
                    Some(TransportKind::Tcp)
                } else if parse_client_ports(transport).is_some() {
                    Some(TransportKind::Udp)
                } else {
                    None
                };
                let Some(kind) = kind else {
                    sock.write_all(unsupported_transport(req.cseq).as_bytes())
                        .await?;
                    continue;
                };
                // One transport per session: the PLAY loop sends every track over
                // the same choice. Refuse a mixed request (461) rather than
                // silently sending a track nowhere.
                if setup_kind.is_some_and(|existing| existing != kind) {
                    sock.write_all(unsupported_transport(req.cseq).as_bytes())
                        .await?;
                    continue;
                }
                match kind {
                    TransportKind::Tcp => {
                        // TCP-interleaved: echo the client's channels + record mode.
                        let default_pair = if track == 0 { "0-1" } else { "2-3" };
                        let (first, _) = parse_interleaved(transport)
                            .or_else(|| parse_interleaved(default_pair))
                            .unwrap_or((RTP_CHANNEL, RTP_CHANNEL + 1));
                        // The ingest demux keys on the interleaved channel, so the
                        // two tracks must never share one. Refuse a collision
                        // (461) rather than silently dropping whichever track the
                        // demux does not reach.
                        let collision = if track == 0 {
                            first == audio_tcp_channel
                        } else {
                            first == video_tcp_channel
                        };
                        if collision {
                            sock.write_all(unsupported_transport(req.cseq).as_bytes())
                                .await?;
                            continue;
                        }
                        if track == 0 {
                            video_tcp_channel = first;
                        } else {
                            audio_tcp_channel = first;
                            audio_setup = true;
                        }
                        setup_kind = Some(TransportKind::Tcp);
                        sock.write_all(
                            setup_response(req.cseq, &session, transport, default_pair).as_bytes(),
                        )
                        .await?;
                    }
                    TransportKind::Udp => {
                        let Some((cl_rtp, cl_rtcp)) = parse_client_ports(transport) else {
                            sock.write_all(unsupported_transport(req.cseq).as_bytes())
                                .await?;
                            continue;
                        };
                        // UDP: bind a server RTP socket per track and advertise it.
                        match (peer_ip, UdpSocket::bind("0.0.0.0:0").await.ok()) {
                            (Some(ip), Some(rtp_sock)) => {
                                let server_rtp_port =
                                    rtp_sock.local_addr().map(|a| a.port()).unwrap_or(0);
                                let media = UdpMedia {
                                    rtp: Arc::new(rtp_sock),
                                    client_rtp: SocketAddr::new(ip, cl_rtp),
                                    server_rtp_port,
                                };
                                if track == 0 {
                                    video_udp = Some(media);
                                } else {
                                    audio_udp = Some(media);
                                    audio_setup = true;
                                }
                                setup_kind = Some(TransportKind::Udp);
                                let record = transport.to_ascii_lowercase().contains("mode=record");
                                sock.write_all(
                                    setup_response_udp(
                                        req.cseq,
                                        &session,
                                        cl_rtp,
                                        cl_rtcp,
                                        server_rtp_port,
                                        server_rtp_port.wrapping_add(1),
                                        record,
                                    )
                                    .as_bytes(),
                                )
                                .await?;
                            }
                            _ => {
                                sock.write_all(unsupported_transport(req.cseq).as_bytes())
                                    .await?;
                            }
                        }
                    }
                }
            }
            "PLAY" => {
                let live = key.filter(|k| playback.get_stream(k).is_ok());
                match live {
                    Some(key) => {
                        // Egress gate: per-app toggle + play token. Defense in
                        // depth alongside the DESCRIBE/SETUP gate.
                        if !player_allowed(&gate, &key, &req, peer).await {
                            sock.write_all(unauthorized(req.cseq).as_bytes()).await?;
                            continue;
                        }
                        sock.write_all(play_response(req.cseq, &session).as_bytes())
                            .await?;
                        let audio_channel = audio_setup.then_some(audio_tcp_channel);
                        return match setup_kind {
                            Some(TransportKind::Udp) => {
                                play_udp(sock, &playback, key, video_udp, audio_udp, shutdown).await
                            }
                            _ => {
                                play(
                                    sock,
                                    &playback,
                                    key,
                                    video_tcp_channel,
                                    audio_channel,
                                    shutdown,
                                )
                                .await
                            }
                        };
                    }
                    None => sock.write_all(not_found(req.cseq).as_bytes()).await?,
                }
            }
            "TEARDOWN" => {
                sock.write_all(simple_ok(req.cseq, &session).as_bytes())
                    .await?;
                return Ok(());
            }
            other => {
                debug!(method = other, "rtsp: unsupported method");
                sock.write_all(not_implemented(req.cseq).as_bytes()).await?;
            }
        }
    }
}

/// Ingest loop: read TCP-interleaved RTP from a publisher, depacketize channel-0
/// video and (when negotiated) the audio channel into access units, and publish
/// them until the publisher disconnects or `shutdown` fires. `carry` is any
/// bytes already buffered after RECORD; `audio` is the negotiated interleaved
/// channel plus the AAC parameters from the SDP.
async fn record<S>(
    mut sock: S,
    session: crate::inbound::PublishSession,
    mut carry: Vec<u8>,
    codec: CodecId,
    config: Option<bytes::Bytes>,
    audio: Option<(u8, AacParams)>,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: AsyncRead + Unpin + Send,
{
    let mut depack = VideoDepack::new(codec);
    let mut audio = audio.map(|(channel, params)| AacIngest::new(channel, &params));
    let mut fails = 0u32;
    drain_record(
        &mut carry,
        &mut depack,
        &session,
        &mut fails,
        &config,
        &mut audio,
    )?;
    let mut read = [0u8; 16 * 1024];
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            n = sock.read(&mut read) => {
                let n = n?;
                if n == 0 { break; }
                carry.extend_from_slice(&read[..n]);
                drain_record(
                    &mut carry,
                    &mut depack,
                    &session,
                    &mut fails,
                    &config,
                    &mut audio,
                )?;
            }
        }
    }
    session.finish().await
}

/// Receive one datagram from the audio RTP socket, or pend forever when no audio
/// transport was negotiated (so the `select!` branch simply never fires).
async fn recv_audio(
    media: &Option<UdpMedia>,
    buf: &mut [u8],
) -> std::io::Result<(usize, SocketAddr)> {
    match media {
        Some(media) => media.rtp.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

/// Ingest loop for **UDP** transport: each datagram on our RTP sockets is one
/// RTP packet — depacketize video and (when negotiated) audio and publish. Ends
/// on the publisher's RTSP control connection closing (TEARDOWN / EOF) or
/// `shutdown`.
async fn record_udp<S>(
    mut sock: S,
    session: crate::inbound::PublishSession,
    udp: UdpMedia,
    codec: CodecId,
    config: Option<bytes::Bytes>,
    audio: Option<(UdpMedia, AacParams)>,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: AsyncRead + Unpin + Send,
{
    let mut depack = VideoDepack::new(codec);
    let (audio_udp, mut audio_state) = match audio {
        Some((udp, params)) => (Some(udp), Some(AacIngest::new(0, &params))),
        None => (None, None),
    };
    let mut dgram = vec![0u8; 64 * 1024];
    let mut audio_dgram = vec![0u8; 64 * 1024];
    let mut ctl = [0u8; 4096];
    let mut fails = 0u32;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            // Publisher closed the RTSP control connection.
            n = sock.read(&mut ctl) => {
                if n.unwrap_or(0) == 0 { break; }
            }
            r = udp.rtp.recv_from(&mut dgram) => {
                let Ok((n, _from)) = r else { continue };
                let Some(header) = RtpHeader::parse(&dgram[..n]) else { continue };
                let payload = &dgram[header.payload_offset..n];
                match depack.push(payload, header.marker, header.timestamp, header.sequence) {
                    Ok(Some(au)) => {
                        fails = 0;
                        publish_au(&session, codec, au, &config)?;
                    }
                    Ok(None) => fails = 0,
                    Err(_) => {
                        fails += 1;
                        if fails >= MAX_CONSECUTIVE_DEPACK_FAILURES {
                            warn!(?codec, "rtsp udp ingest: repeated depacketize \
                                  failures — aborting (codec mismatch?)");
                            break;
                        }
                    }
                }
            }
            r = recv_audio(&audio_udp, &mut audio_dgram), if audio_state.is_some() => {
                let Ok((n, _from)) = r else { continue };
                let Some(header) = RtpHeader::parse(&audio_dgram[..n]) else { continue };
                let payload = &audio_dgram[header.payload_offset..n];
                if let Some(state) = audio_state.as_mut() {
                    state.push(
                        &session,
                        payload,
                        header.marker,
                        header.timestamp,
                        header.sequence,
                    )?;
                }
            }
        }
    }
    session.finish().await
}

/// Egress for **UDP** transport: packetize each track's access units to RTP and
/// send every packet as a datagram to the player's per-track `client_port`.
/// Video and audio use independently bound sockets. Stops when the stream ends,
/// the player closes the RTSP control connection, or shutdown.
async fn play_udp<S>(
    mut sock: S,
    playback: &Arc<dyn PlaybackRegistry>,
    key: StreamKey,
    video_udp: Option<UdpMedia>,
    audio_udp: Option<UdpMedia>,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: AsyncRead + Unpin + Send,
{
    let handle = playback.get_stream(&key)?;
    let codec = stream_video_codec(&handle);
    // Replay the GOP/instant-start (parameter sets + a keyframe), then live.
    let mut sub = handle.subscribe_resilient();
    let mut packetizer = packetizer_for(codec);
    let mut pkts: Vec<Vec<u8>> = Vec::new();
    let mut audio_packetizer = AacPacketizer::new(PT_AAC, SSRC_AUDIO, 1400);
    let mut audio_pkts: Vec<Vec<u8>> = Vec::new();
    let audio = audio_udp.and_then(|u| aac_track(&handle).map(|t| (u, t)));
    let mut ctl = [0u8; 4096];
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            n = sock.read(&mut ctl) => {
                if n.unwrap_or(0) == 0 { break; } // player gone / TEARDOWN
            }
            frame = sub.recv() => {
                let Some(frame) = frame else { break };
                if frame.is_video() {
                    if frame.codec != codec {
                        continue;
                    }
                    let Some(video) = video_udp.as_ref() else { continue };
                    let timestamp = (frame.pts.max(0) as u64).wrapping_mul(90) as u32;
                    packetizer.packetize_into(&frame.data, timestamp, &mut pkts);
                    for pkt in pkts.iter() {
                        if video.rtp.send_to(pkt, video.client_rtp).await.is_err() {
                            return Ok(());
                        }
                    }
                } else if frame.is_audio() {
                    let Some((media, info)) = audio.as_ref() else { continue };
                    if frame.codec != CodecId::AAC
                        || frame.flags.contains(crate::FrameFlags::CONFIG)
                    {
                        continue;
                    }
                    let raw = strip_adts(&frame.data);
                    if raw.is_empty() {
                        continue;
                    }
                    // Audio RTP clock is the sample rate (e.g. 48 kHz).
                    let timestamp =
                        (frame.pts.max(0) as u128 * info.sample_rate as u128 / 1000) as u32;
                    if let Err(e) =
                        audio_packetizer.try_packetize_into(raw, timestamp, &mut audio_pkts)
                    {
                        warn!(?e, "rtsp egress: AAC access unit dropped (UDP)");
                        continue;
                    }
                    for pkt in audio_pkts.iter() {
                        if media.rtp.send_to(pkt, media.client_rtp).await.is_err() {
                            return Ok(());
                        }
                    }
                }
            }
        }
    }
    // The server ports were advertised in SETUP; touch the field so the
    // transport struct stays fully read.
    let _ = video_udp.as_ref().map(|u| u.server_rtp_port);
    Ok(())
}

/// Consume whole interleaved frames from `buf`, depacketizing channel-0 video
/// RTP and (when negotiated) the audio channel into access units and publishing
/// them. Leaves any partial frame in `buf`.
fn drain_record(
    buf: &mut Vec<u8>,
    depack: &mut VideoDepack,
    session: &crate::inbound::PublishSession,
    fails: &mut u32,
    config: &Option<bytes::Bytes>,
    audio: &mut Option<AacIngest>,
) -> Result<()> {
    // Desync guard: interleaved data must begin with `$`. Anything else means
    // the peer isn't speaking TCP-interleaved RTP (e.g. it negotiated UDP but
    // dumped bytes here) — bail instead of mis-framing on stray `$` bytes and
    // flooding logs with bogus NAL types.
    if buf.first().is_some_and(|&b| b != b'$') {
        return Err(crate::StreamError::protocol(
            "rtsp ingest: non-interleaved data on control connection",
        ));
    }
    let codec = depack.codec();
    let mut consumed = 0;
    while let Some((frame, len)) = InterleavedFrame::parse(&buf[consumed..]) {
        consumed += len;
        // Demux by the negotiated interleaved channel: audio on its SETUP
        // channel (2 by default), video on channel 0. Every other channel
        // (including the odd RTCP channels) is ignored.
        if let Some(audio) = audio.as_mut() {
            if frame.channel == audio.channel {
                if let Some(header) = RtpHeader::parse(frame.payload) {
                    let payload = &frame.payload[header.payload_offset..];
                    audio.push(
                        session,
                        payload,
                        header.marker,
                        header.timestamp,
                        header.sequence,
                    )?;
                }
                continue;
            }
        }
        if frame.channel != 0 {
            continue;
        }
        let Some(header) = RtpHeader::parse(frame.payload) else {
            continue;
        };
        let payload = &frame.payload[header.payload_offset..];
        match depack.push(payload, header.marker, header.timestamp, header.sequence) {
            Ok(Some(au)) => {
                *fails = 0;
                publish_au(session, codec, au, config)?;
            }
            Ok(None) => *fails = 0,
            Err(_) => {
                *fails += 1;
                if *fails >= MAX_CONSECUTIVE_DEPACK_FAILURES {
                    warn!(
                        ?codec,
                        "rtsp ingest: repeated depacketize failures — \
                          aborting (codec mismatch or corrupt RTP?)"
                    );
                    return Err(crate::StreamError::protocol(
                        "rtsp ingest: depacketize failure threshold",
                    ));
                }
            }
        }
    }
    buf.drain(..consumed);
    Ok(())
}

/// Stream `key`'s video (and, when negotiated, AAC audio) as interleaved RTP
/// until the stream ends, the client disconnects, or `shutdown` fires.
#[allow(clippy::too_many_arguments)]
async fn play<S>(
    mut sock: S,
    playback: &Arc<dyn PlaybackRegistry>,
    key: StreamKey,
    video_channel: u8,
    audio_channel: Option<u8>,
    shutdown: CancellationToken,
) -> Result<()>
where
    S: AsyncWrite + Unpin + Send,
{
    let handle = playback.get_stream(&key)?;
    let codec = stream_video_codec(&handle);
    let packetizer = packetizer_for(codec);
    // Audio is served only when the client SETUP the audio track and the stream
    // still has an AAC config.
    let audio = audio_channel.and_then(|channel| {
        aac_track(&handle).map(|track| AudioEgress {
            packetizer: AacPacketizer::new(PT_AAC, SSRC_AUDIO, 1400),
            channel,
            clock: track.sample_rate,
            pkts: Vec::new(),
        })
    });

    // Replay the instant-start buffer then forward live frames; a write error
    // means the player disconnected, which ends the session gracefully.
    let mut sink = RtspSink {
        sock: &mut sock,
        packetizer,
        codec,
        video_channel,
        pkts: Vec::new(),
        wbuf: Vec::with_capacity(1500),
        audio,
    };
    handle.drive_to(&shutdown, &mut sink).await
}

/// Per-session AAC egress state: the packetizer, its interleaved channel, the
/// audio RTP clock (sample rate), and recycled packet buffers.
struct AudioEgress {
    packetizer: AacPacketizer,
    channel: u8,
    clock: u32,
    pkts: Vec<Vec<u8>>,
}

/// Streams a stream's frames to one RTSP player as interleaved RTP-over-TCP.
struct RtspSink<'a, S> {
    sock: &'a mut S,
    packetizer: RtpPacketizer,
    /// The negotiated video codec; frames of any other codec are skipped.
    codec: CodecId,
    /// The negotiated interleaved channel for video RTP.
    video_channel: u8,
    /// Reused across frames: the per-frame RTP packet buffers.
    pkts: Vec<Vec<u8>>,
    /// Reused across frames: the interleaved-framing write buffer.
    wbuf: Vec<u8>,
    /// Audio egress when the client SETUP the AAC track.
    audio: Option<AudioEgress>,
}

#[async_trait::async_trait]
impl<S> crate::bus::FrameSink for RtspSink<'_, S>
where
    S: AsyncWrite + Unpin + Send,
{
    async fn send(&mut self, frame: Arc<MediaFrame>) -> Result<ControlFlow<()>> {
        // A write error means the player disconnected — stop the drive cleanly.
        match send_frame(
            self.sock,
            &mut self.packetizer,
            self.codec,
            self.video_channel,
            &mut self.pkts,
            &mut self.wbuf,
            &mut self.audio,
            &frame,
        )
        .await
        {
            Ok(()) => Ok(ControlFlow::Continue(())),
            Err(_) => Ok(ControlFlow::Break(())),
        }
    }
}

/// Send one media frame over the TCP-interleaved transport. Video goes to the
/// video channel; AAC (when negotiated) to the audio channel after stripping any
/// ADTS header. CONFIG frames are skipped for both.
#[allow(clippy::too_many_arguments)]
async fn send_frame<S>(
    sock: &mut S,
    packetizer: &mut RtpPacketizer,
    codec: CodecId,
    video_channel: u8,
    pkts: &mut Vec<Vec<u8>>,
    wbuf: &mut Vec<u8>,
    audio: &mut Option<AudioEgress>,
    frame: &MediaFrame,
) -> std::io::Result<()>
where
    S: AsyncWrite + Unpin,
{
    if frame.is_video() {
        if frame.codec != codec {
            return Ok(()); // only the negotiated video codec is served
        }
        // Clamp to 0 before scaling: a negative PTS cast straight to u64 would
        // become an enormous value and make the RTP timestamp jump wildly.
        let timestamp = (frame.pts.max(0) as u64).wrapping_mul(90) as u32; // ms → 90 kHz
        packetizer.packetize_into(&frame.data, timestamp, pkts);
        // Coalesce every interleaved RTP packet of this access unit into one write
        // (and one reused buffer) rather than a syscall + allocation per packet.
        wbuf.clear();
        for pkt in pkts.iter() {
            frame_interleaved(video_channel, pkt, wbuf);
        }
        return sock.write_all(wbuf).await;
    }
    if !frame.is_audio() {
        return Ok(());
    }
    let Some(audio) = audio.as_mut() else {
        return Ok(()); // the client did not SETUP the audio track
    };
    if frame.codec != CodecId::AAC || frame.flags.contains(crate::FrameFlags::CONFIG) {
        return Ok(());
    }
    let raw = strip_adts(&frame.data);
    if raw.is_empty() {
        return Ok(());
    }
    // Audio RTP timestamp is in the sample clock (e.g. 48 kHz), not 90 kHz.
    let timestamp = (frame.pts.max(0) as u128 * audio.clock as u128 / 1000) as u32;
    if let Err(e) = audio
        .packetizer
        .try_packetize_into(raw, timestamp, &mut audio.pkts)
    {
        warn!(?e, "rtsp egress: AAC access unit dropped (TCP)");
        return Ok(());
    }
    wbuf.clear();
    for pkt in audio.pkts.iter() {
        frame_interleaved(audio.channel, pkt, wbuf);
    }
    sock.write_all(wbuf).await
}

/// Append an RTP packet framed for the RTSP TCP-interleaved transport to `out`:
/// `$` + 1-byte channel + 2-byte big-endian length + the RTP packet.
fn frame_interleaved(channel: u8, rtp: &[u8], out: &mut Vec<u8>) {
    out.push(b'$');
    out.push(channel);
    out.extend_from_slice(&(rtp.len() as u16).to_be_bytes());
    out.extend_from_slice(rtp);
}

/// Read one RTSP request (headers + any `Content-Length` body — e.g. the SDP of
/// an `ANNOUNCE`) from `sock`, returning `None` on a clean EOF. Bytes past the
/// request (e.g. interleaved RTP after `RECORD`) stay in `buf`.
async fn read_request<S>(sock: &mut S, buf: &mut Vec<u8>) -> Result<Option<(RtspRequest, Vec<u8>)>>
where
    S: AsyncRead + Unpin + Send,
{
    let mut tmp = [0u8; 1024];
    loop {
        if let Some(end) = find_double_crlf(buf) {
            let head = String::from_utf8_lossy(&buf[..end]).into_owned();
            let Some(req) = RtspRequest::parse(&head) else {
                buf.drain(..end);
                return Ok(None);
            };
            let want = content_length(&req);
            // Wait for the full body to arrive.
            while buf.len() < end + want {
                let n = sock.read(&mut tmp).await?;
                if n == 0 {
                    return Ok(None);
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            let body = buf[end..end + want].to_vec();
            buf.drain(..end + want);
            return Ok(Some((req, body)));
        }
        let n = sock.read(&mut tmp).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&tmp[..n]);
        if buf.len() > 64 * 1024 {
            return Err(crate::StreamError::protocol("rtsp request too large"));
        }
    }
}

/// The request's `Content-Length`, or 0.
fn content_length(req: &RtspRequest) -> usize {
    req.headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(0)
}

fn find_double_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n").map(|p| p + 4)
}

/// Map an RTSP URI (`rtsp://host[:port]/app/stream[/trackID][?q]`) to a stream.
fn stream_key_from_uri(uri: &str) -> Option<StreamKey> {
    let rest = uri.strip_prefix("rtsp://")?;
    let path = rest.split_once('/').map(|(_, p)| p)?;
    let path = path.split(['?', ';']).next().unwrap_or(path);
    let mut segs = path.split('/').filter(|s| !s.is_empty());
    let app = segs.next()?;
    let stream = segs.next()?;
    Some(StreamKey::new(app, stream))
}

// ── Response builders ────────────────────────────────────────────────────────

fn options_response(cseq: u32) -> String {
    format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\
         Public: OPTIONS, DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n"
    )
}

fn build_sdp(codec: CodecId, audio: Option<&AacTrack>) -> String {
    // Minimal elementary description; the player learns video parameter sets
    // in-band. Audio is AAC-hbr (RFC 3640) with the AudioSpecificConfig in the
    // `config=` parameter so players can configure the decoder up front.
    let enc = if codec == CodecId::H265 {
        "H265"
    } else {
        "H264"
    };
    let mut sdp = format!(
        "v=0\r\n\
         o=- 0 0 IN IP4 0.0.0.0\r\n\
         s=arcly-stream\r\n\
         t=0 0\r\n\
         m=video 0 RTP/AVP 96\r\n\
         a=rtpmap:96 {enc}/90000\r\n\
         a=control:streamid=0\r\n"
    );
    if let Some(audio) = audio {
        sdp.push_str(&format!(
            "m=audio 0 RTP/AVP {PT_AAC}\r\n\
             a=rtpmap:{PT_AAC} MPEG4-GENERIC/{}/{}\r\n\
             a=fmtp:{PT_AAC} streamtype=5;profile-level-id=1;mode=AAC-hbr;\
             sizelength=13;indexlength=3;indexdeltalength=3;config={}\r\n\
             a=control:streamid=1\r\n",
            audio.sample_rate,
            audio.channels,
            hex_encode(&audio.asc)
        ));
    }
    sdp
}

/// The stream's video codec, read from its cached CONFIG frame — synchronous, no
/// subscription and no wait (the bus caches the config via `ArcSwap`). Defaults
/// to H.264 when no video config has been cached yet.
fn stream_video_codec(handle: &crate::bus::StreamHandle) -> CodecId {
    handle
        .cached_configs()
        .0
        .map(|f| f.codec)
        .unwrap_or(CodecId::H264)
}

/// A packetizer for `codec` with the RTSP server's SSRC and MTU.
fn packetizer_for(codec: CodecId) -> RtpPacketizer {
    if codec == CodecId::H265 {
        RtpPacketizer::new_h265(PT_H264, SSRC_VIDEO, 1400)
    } else {
        RtpPacketizer::new(PT_H264, SSRC_VIDEO, 1400)
    }
}

fn describe_response(cseq: u32, uri: &str, sdp: &str) -> String {
    format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\
         Content-Base: {uri}\r\nContent-Type: application/sdp\r\n\
         Content-Length: {}\r\n\r\n{sdp}",
        sdp.len()
    )
}

fn setup_response(cseq: u32, session: &str, client_transport: &str, default_pair: &str) -> String {
    // Echo the client's interleaved channel pair (default per track) and preserve
    // `mode=record` for publishers, so the negotiated transport matches exactly.
    let interleaved = client_transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("interleaved="))
        .unwrap_or(default_pair);
    let mode =
        if client_transport.contains("mode=record") || client_transport.contains("mode=RECORD") {
            ";mode=record"
        } else {
            ""
        };
    format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\
         Transport: RTP/AVP/TCP;unicast;interleaved={interleaved}{mode}\r\n\
         Session: {session}\r\n\r\n"
    )
}

#[allow(clippy::too_many_arguments)]
fn setup_response_udp(
    cseq: u32,
    session: &str,
    client_rtp: u16,
    client_rtcp: u16,
    server_rtp: u16,
    server_rtcp: u16,
    record: bool,
) -> String {
    let mode = if record { ";mode=record" } else { "" };
    format!(
        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n\
         Transport: RTP/AVP;unicast;client_port={client_rtp}-{client_rtcp};\
         server_port={server_rtp}-{server_rtcp}{mode}\r\n\
         Session: {session}\r\n\r\n"
    )
}

fn unsupported_transport(cseq: u32) -> String {
    format!("RTSP/1.0 461 Unsupported Transport\r\nCSeq: {cseq}\r\n\r\n")
}

fn play_response(cseq: u32, session: &str) -> String {
    format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {session}\r\nRange: npt=0.000-\r\n\r\n")
}

fn simple_ok(cseq: u32, session: &str) -> String {
    format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: {session}\r\n\r\n")
}

fn not_implemented(cseq: u32) -> String {
    format!("RTSP/1.0 501 Not Implemented\r\nCSeq: {cseq}\r\n\r\n")
}

fn not_found(cseq: u32) -> String {
    format!("RTSP/1.0 404 Not Found\r\nCSeq: {cseq}\r\n\r\n")
}

fn unauthorized(cseq: u32) -> String {
    // `WWW-Authenticate` is the Basic-auth challenge: players such as ffmpeg
    // and VLC only send credentials after the server asks for them, so a bare
    // 401 reads as "authorization failed" instead of "present Basic auth".
    format!(
        "RTSP/1.0 401 Unauthorized\r\nCSeq: {cseq}\r\n\
         WWW-Authenticate: Basic realm=\"screen-spy\"\r\n\r\n"
    )
}

/// A fresh, hard-to-guess RTSP session id (hex), unique per connection. Seeded
/// from the OS-backed `RandomState`, so no RNG dependency is pulled in.
fn new_session_id() -> String {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let mut h = RandomState::new().build_hasher();
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    format!("{:016X}", h.finish())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::rtsp::message::{InterleavedFrame, RtspResponse};

    #[test]
    fn interleaved_frame_round_trips() {
        let rtp = [0x80u8, 0xE0, 0x00, 0x01, 0xAA, 0xBB];
        let mut framed = Vec::new();
        frame_interleaved(0, &rtp, &mut framed);
        assert_eq!(framed[0], b'$');
        let (f, used) = InterleavedFrame::parse(&framed).expect("parse");
        assert_eq!(used, framed.len());
        assert_eq!(f.channel, 0);
        assert_eq!(f.payload, &rtp);
    }

    #[test]
    fn stream_key_parsed_from_uri_variants() {
        let k = stream_key_from_uri("rtsp://host:554/live/cam").unwrap();
        assert_eq!((k.app.as_str(), k.stream_id.as_str()), ("live", "cam"));
        // trailing track/control + query are stripped.
        let k = stream_key_from_uri("rtsp://h/live/cam/streamid=0?x=1").unwrap();
        assert_eq!((k.app.as_str(), k.stream_id.as_str()), ("live", "cam"));
        assert!(stream_key_from_uri("rtsp://host/onlyapp").is_none());
    }

    #[test]
    fn uri_token_extracted() {
        assert_eq!(
            uri_token("rtsp://h/live/cam?token=abc").as_deref(),
            Some("abc")
        );
        assert_eq!(uri_token("rtsp://h/live/cam").as_deref(), None);
    }

    fn header(name: &str, value: &str) -> (String, String) {
        (name.to_string(), value.to_string())
    }

    #[test]
    fn basic_auth_uses_password_as_the_token() {
        use base64::Engine as _;
        let creds = BASE64.encode("screen-spy:sekret");
        let headers = vec![header("Authorization", &format!("Basic {creds}"))];
        assert_eq!(basic_auth_token(&headers).as_deref(), Some("sekret"));
    }

    #[test]
    fn basic_auth_accepts_user_only_as_the_token() {
        use base64::Engine as _;
        let user_only = BASE64.encode("sekret:");
        let headers = vec![header("Authorization", &format!("Basic {user_only}"))];
        assert_eq!(basic_auth_token(&headers).as_deref(), Some("sekret"));

        // No colon at all is also a bare token.
        let bare = BASE64.encode("sekret");
        let headers = vec![header("Authorization", &format!("Basic {bare}"))];
        assert_eq!(basic_auth_token(&headers).as_deref(), Some("sekret"));
    }

    #[test]
    fn basic_auth_is_case_insensitive_and_ignores_non_basic_schemes() {
        use base64::Engine as _;
        let creds = BASE64.encode("u:pw");
        let headers = vec![header("authorization", &format!("basic {creds}"))];
        assert_eq!(basic_auth_token(&headers).as_deref(), Some("pw"));

        let bearer = vec![header("Authorization", &format!("Bearer {creds}"))];
        assert_eq!(basic_auth_token(&bearer), None);
        assert_eq!(basic_auth_token(&[]), None);
    }

    #[test]
    fn egress_token_prefers_basic_auth_over_the_query() {
        use base64::Engine as _;
        let creds = BASE64.encode("u:pass");
        let req = RtspRequest {
            method: "PLAY".into(),
            uri: "rtsp://h/live/cam?token=query-token".into(),
            cseq: 1,
            headers: vec![header("Authorization", &format!("Basic {creds}"))],
        };
        assert_eq!(egress_token(&req).as_deref(), Some("pass"));

        let query_only = RtspRequest {
            method: "PLAY".into(),
            uri: "rtsp://h/live/cam?token=query-token".into(),
            cseq: 1,
            headers: vec![],
        };
        assert_eq!(egress_token(&query_only).as_deref(), Some("query-token"));
    }

    #[test]
    fn announce_request_parses_with_body_len() {
        let req = RtspRequest::parse(
            "ANNOUNCE rtsp://h/live/cam RTSP/1.0\r\nCSeq: 2\r\nContent-Length: 5\r\n",
        )
        .unwrap();
        assert_eq!(req.method, "ANNOUNCE");
        assert_eq!(content_length(&req), 5);
        assert_eq!(
            stream_key_from_uri(&req.uri).map(|k| (k.app.to_string(), k.stream_id.to_string())),
            Some(("live".into(), "cam".into()))
        );
    }

    #[test]
    fn responses_are_well_formed() {
        assert!(options_response(2).contains("Public: OPTIONS"));
        let d = describe_response(3, "rtsp://h/live/cam", &build_sdp(CodecId::H264, None));
        assert!(build_sdp(CodecId::H265, None).contains("H265/90000"));
        let parsed = RtspResponse::parse(
            d.split("\r\n\r\n").next().unwrap(),
            d.split("\r\n\r\n").nth(1).unwrap_or("").to_string(),
        )
        .expect("response parses");
        assert_eq!(parsed.header("Content-Type"), Some("application/sdp"));
        let setup = setup_response(4, "DEADBEEF", "RTP/AVP/TCP;unicast;interleaved=0-1", "0-1");
        assert!(setup.contains("interleaved=0-1"));
        assert!(setup.contains("Session: DEADBEEF"));
        // A record-mode client gets mode=record echoed back.
        let rec = setup_response(
            5,
            "S",
            "RTP/AVP/TCP;unicast;interleaved=0-1;mode=record",
            "0-1",
        );
        assert!(rec.contains("mode=record"));
        // UDP-only request is refused with 461 (so clients retry over TCP).
        assert!(unsupported_transport(6).starts_with("RTSP/1.0 461"));
        assert!(not_found(7).starts_with("RTSP/1.0 404"));
        // A rejected play request challenges Basic auth so players retry with
        // credentials instead of giving up on the bare 401.
        assert!(unauthorized(10).contains("WWW-Authenticate: Basic"));
    }

    #[test]
    fn audio_setup_echoes_the_audio_channel_pair() {
        // No interleaved= in the client request → the audio default 2-3 is used.
        let resp = setup_response(8, "S", "RTP/AVP/TCP;unicast", "2-3");
        assert!(resp.contains("interleaved=2-3"));
        // An explicit client pair is echoed verbatim.
        let resp = setup_response(9, "S", "RTP/AVP/TCP;unicast;interleaved=6-7", "2-3");
        assert!(resp.contains("interleaved=6-7"));
    }

    #[test]
    fn sdp_advertises_video_only_without_an_aac_config() {
        let sdp = build_sdp(CodecId::H264, None);
        assert!(sdp.contains("m=video 0 RTP/AVP 96"));
        assert!(!sdp.contains("m=audio"));
        assert!(!sdp.contains("MPEG4-GENERIC"));
    }

    #[test]
    fn sdp_advertises_aac_audio_with_asc_config() {
        let audio = AacTrack {
            sample_rate: 48_000,
            channels: 2,
            asc: bytes::Bytes::from_static(&[0x11, 0x90]),
        };
        let sdp = build_sdp(CodecId::H264, Some(&audio));
        assert!(sdp.contains("m=audio 0 RTP/AVP 97"));
        assert!(sdp.contains("a=rtpmap:97 MPEG4-GENERIC/48000/2"));
        assert!(sdp.contains(
            "a=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;\
             sizelength=13;indexlength=3;indexdeltalength=3;config=1190"
        ));
        assert!(sdp.contains("a=control:streamid=1"));
        // Video stays streamid=0.
        assert!(sdp.contains("a=control:streamid=0"));
        // The client-side SDP parser agrees: it sees the AAC track and resolves
        // its SETUP control URL to streamid=1.
        let parsed = Sdp::parse(&sdp);
        assert!(parsed.has_aac_audio());
        assert_eq!(parsed.media[1].clock_rate, Some(48_000));
        assert_eq!(
            parsed.first_audio_control("rtsp://h/live/cam"),
            Some("rtsp://h/live/cam/streamid=1".to_string())
        );
    }

    #[test]
    fn track_id_parsed_from_setup_uri() {
        assert_eq!(track_id_from_uri("rtsp://h/live/cam"), 0);
        assert_eq!(track_id_from_uri("rtsp://h/live/cam/streamid=0"), 0);
        assert_eq!(track_id_from_uri("rtsp://h/live/cam/streamid=1"), 1);
        assert_eq!(track_id_from_uri("rtsp://h/live/cam/trackID=1"), 1);
        assert_eq!(track_id_from_uri("rtsp://h/live/cam/trackId=1?x=1"), 1);
    }

    #[test]
    fn strip_adts_handles_headers_and_raw_frames() {
        let mut no_crc = vec![0xFF, 0xF1, 0x50, 0x80, 0x00, 0x1F, 0xFC];
        no_crc.extend_from_slice(&[0xAA, 0xBB]);
        assert_eq!(strip_adts(&no_crc), &[0xAA, 0xBB]);

        // protection_absent = 0 → a 2-byte CRC follows the 7-byte header.
        let mut crc = vec![0xFF, 0xF0, 0x50, 0x80, 0x00, 0x1F, 0xFC, 0xC0, 0xDE];
        crc.extend_from_slice(&[0x11, 0x22]);
        assert_eq!(strip_adts(&crc), &[0x11, 0x22]);

        // Raw AAC (no syncword) passes through untouched.
        assert_eq!(strip_adts(&[0x21, 0x22]), &[0x21, 0x22]);
        // Truncated ADTS is dropped.
        assert!(strip_adts(&[0xFF, 0xF1, 0x00]).is_empty());
    }

    #[test]
    fn aac_track_derived_from_cached_config() {
        use crate::frame::FrameFlags;
        let handle = crate::bus::StreamHandle::new("live".into(), "cam".into(), 16);
        assert!(aac_track(&handle).is_none(), "no config cached yet");

        let mut cfg =
            MediaFrame::new_audio(0, bytes::Bytes::from_static(&[0x11, 0x90]), CodecId::AAC);
        cfg.flags |= FrameFlags::CONFIG;
        handle.publish_frame(cfg).unwrap();
        let track = aac_track(&handle).expect("AAC config cached");
        assert_eq!(track.sample_rate, 48_000);
        assert_eq!(track.channels, 2);
        assert_eq!(&track.asc[..], &[0x11, 0x90]);
    }

    #[tokio::test]
    async fn rtsps_describes_over_tls_and_refuses_plaintext() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_util::sync::CancellationToken;

        let (server_cfg, client_cfg) = crate::protocol::tls_test::pair();
        let engine = crate::Engine::builder()
            .application(crate::AppSpec::new("live").gop_cache(8))
            .build();
        // A live stream so DESCRIBE resolves rather than returning 404.
        crate::PublishRegistry::start_publish(
            engine.as_ref(),
            &crate::StreamKey::new("live", "cam"),
        )
        .await
        .unwrap();

        // RtspServer::run binds internally, so reserve a free port first.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = probe.local_addr().unwrap();
        drop(probe);

        let rtsp = RtspServer::new(
            engine.clone(),
            crate::inbound::IngestContext::new(engine.clone()),
            bind,
        )
        .with_tls(server_cfg);
        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let task = tokio::spawn(async move { rtsp.run(run_shutdown).await });

        let mut up = false;
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(bind).await.is_ok() {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(up, "rtsps listener did not bind");

        // TLS handshake + DESCRIBE over the encrypted connection.
        let connector = tokio_rustls::TlsConnector::from(client_cfg);
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tcp = tokio::net::TcpStream::connect(bind).await.unwrap();
        let mut tls = connector.connect(server_name, tcp).await.unwrap();
        let describe =
            "DESCRIBE rtsp://h/live/cam RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n";
        tls.write_all(describe.as_bytes()).await.unwrap();
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        while !out.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = tls.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let text = String::from_utf8_lossy(&out);
        assert!(
            text.starts_with("RTSP/1.0 200"),
            "unexpected DESCRIBE: {text}"
        );
        assert!(text.contains("application/sdp"), "missing SDP: {text}");

        // A plaintext RTSP client on the TLS port must never receive a 200.
        let mut plain = tokio::net::TcpStream::connect(bind).await.unwrap();
        plain.write_all(describe.as_bytes()).await.unwrap();
        let mut pbuf = Vec::new();
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            plain.read_to_end(&mut pbuf),
        )
        .await;
        assert!(
            !String::from_utf8_lossy(&pbuf).starts_with("RTSP/1.0 200"),
            "plaintext RTSP reached the RTSPS handler"
        );

        shutdown.cancel();
        let _ = task.await;
    }

    #[test]
    fn rtp_clock_normalizes_unwraps_and_stays_monotonic() {
        // The first timestamp becomes 0 ms; later ones advance by the sample
        // delta converted at the SDP clock rate.
        let mut c = RtpClock::new(48_000);
        assert_eq!(c.timestamp_ms(5000), 0, "first packet is the origin");
        assert_eq!(c.timestamp_ms(5000 + 48), 1);
        assert_eq!(c.timestamp_ms(5000 + 960), 20);

        // 32-bit wrap: a forward step across u32::MAX is still +48 samples.
        let mut w = RtpClock::new(48_000);
        assert_eq!(w.timestamp_ms(u32::MAX - 23), 0);
        assert_eq!(
            w.timestamp_ms(24),
            1,
            "elapsed = 48 samples across the wrap"
        );

        // A reordered/duplicate packet never moves PTS backwards.
        let mut m = RtpClock::new(1000);
        assert_eq!(m.timestamp_ms(0), 0);
        assert_eq!(m.timestamp_ms(1000), 1000);
        assert_eq!(m.timestamp_ms(500), 1000, "backwards packet clamps");
        assert_eq!(m.timestamp_ms(2000), 2000);
    }

    #[test]
    fn aac_params_extracted_from_announce_sdp() {
        let sdp = Sdp::parse(
            "m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
             m=audio 0 RTP/AVP 97\r\na=rtpmap:97 MPEG4-GENERIC/44100/2\r\n\
             a=fmtp:97 mode=AAC-hbr;sizelength=13;indexlength=3;config=1210\r\n",
        );
        let params = AacParams::from_sdp(&sdp).expect("AAC track announced");
        assert_eq!(params.clock_rate, 44_100);
        assert_eq!(params.size_length, 13);
        assert_eq!(params.index_length, 3);
        assert_eq!(params.config.as_deref(), Some(&[0x12, 0x10][..]));

        // A video-only ANNOUNCE advertises no audio.
        let video = Sdp::parse("m=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n");
        assert!(AacParams::from_sdp(&video).is_none());
    }

    /// An ungated RTSP server over a live `live/cam` stream with **no** cached
    /// AAC config (so the player path has no audio track to serve).
    async fn plain_rtsp_server() -> (
        SocketAddr,
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<crate::Result<()>>,
    ) {
        let engine = crate::Engine::builder()
            .application(crate::AppSpec::new("live").gop_cache(8))
            .build();
        crate::PublishRegistry::start_publish(
            engine.as_ref(),
            &crate::StreamKey::new("live", "cam"),
        )
        .await
        .unwrap();

        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = probe.local_addr().unwrap();
        drop(probe);

        let rtsp = RtspServer::new(
            engine.clone(),
            crate::inbound::IngestContext::new(engine.clone()),
            bind,
        );
        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let task = tokio::spawn(async move { rtsp.run(run_shutdown).await });
        let mut up = false;
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(bind).await.is_ok() {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(up, "rtsp listener did not bind");
        (bind, shutdown, task)
    }

    #[tokio::test]
    async fn publisher_audio_setup_accepted_from_announce_sdp() {
        let (bind, shutdown, task) = plain_rtsp_server().await;
        let sdp = "v=0\r\n\
                   m=video 0 RTP/AVP 96\r\n\
                   a=rtpmap:96 H264/90000\r\n\
                   a=control:trackID=0\r\n\
                   m=audio 0 RTP/AVP 97\r\n\
                   a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
                   a=fmtp:97 mode=AAC-hbr;sizelength=13;indexlength=3;config=1190\r\n\
                   a=control:trackID=1\r\n";
        let announce = format!(
            "ANNOUNCE rtsp://127.0.0.1/live/cam RTSP/1.0\r\n\
             CSeq: 1\r\nContent-Length: {}\r\n\r\n{}",
            sdp.len(),
            sdp
        );
        let responses = rtsp_conversation(
            bind,
            &[
                announce.as_str(),
                "SETUP rtsp://127.0.0.1/live/cam/trackID=1 RTSP/1.0\r\n\
                 CSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3;mode=record\r\n\r\n",
            ],
        )
        .await;
        assert!(
            responses[0].starts_with("RTSP/1.0 200"),
            "ANNOUNCE failed: {}",
            responses[0]
        );
        assert!(
            responses[1].starts_with("RTSP/1.0 200"),
            "publisher audio SETUP must be accepted from the announced SDP: {}",
            responses[1]
        );
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn publisher_audio_setup_refused_when_sdp_announces_no_audio() {
        let (bind, shutdown, task) = plain_rtsp_server().await;
        let sdp = "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H264/90000\r\n\
                   a=control:trackID=0\r\n";
        let announce = format!(
            "ANNOUNCE rtsp://127.0.0.1/live/cam RTSP/1.0\r\n\
             CSeq: 1\r\nContent-Length: {}\r\n\r\n{}",
            sdp.len(),
            sdp
        );
        let responses = rtsp_conversation(
            bind,
            &[
                announce.as_str(),
                "SETUP rtsp://127.0.0.1/live/cam/trackID=1 RTSP/1.0\r\n\
                 CSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3;mode=record\r\n\r\n",
            ],
        )
        .await;
        assert!(responses[0].starts_with("RTSP/1.0 200"));
        assert!(
            responses[1].starts_with("RTSP/1.0 404"),
            "audio SETUP without an announced audio track must be 404: {}",
            responses[1]
        );
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn publisher_audio_setup_on_video_interleaved_channel_is_refused() {
        let (bind, shutdown, task) = plain_rtsp_server().await;
        let sdp = "v=0\r\n\
                   m=video 0 RTP/AVP 96\r\n\
                   a=rtpmap:96 H264/90000\r\n\
                   a=control:trackID=0\r\n\
                   m=audio 0 RTP/AVP 97\r\n\
                   a=rtpmap:97 MPEG4-GENERIC/48000/2\r\n\
                   a=fmtp:97 mode=AAC-hbr;sizelength=13;indexlength=3;config=1190\r\n\
                   a=control:trackID=1\r\n";
        let announce = format!(
            "ANNOUNCE rtsp://127.0.0.1/live/cam RTSP/1.0\r\n\
             CSeq: 1\r\nContent-Length: {}\r\n\r\n{}",
            sdp.len(),
            sdp
        );
        let responses = rtsp_conversation(
            bind,
            &[
                announce.as_str(),
                "SETUP rtsp://127.0.0.1/live/cam/trackID=0 RTSP/1.0\r\n\
                 CSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
                // Audio reusing the video channel would be silently swallowed by
                // the demux, so it must be refused with 461.
                "SETUP rtsp://127.0.0.1/live/cam/trackID=1 RTSP/1.0\r\n\
                 CSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
                // A distinct channel is accepted.
                "SETUP rtsp://127.0.0.1/live/cam/trackID=1 RTSP/1.0\r\n\
                 CSeq: 4\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3;mode=record\r\n\r\n",
            ],
        )
        .await;
        assert!(responses[0].starts_with("RTSP/1.0 200"), "{}", responses[0]);
        assert!(
            responses[1].starts_with("RTSP/1.0 200"),
            "video SETUP must succeed: {}",
            responses[1]
        );
        assert!(
            responses[2].starts_with("RTSP/1.0 461"),
            "audio SETUP on the video interleaved channel must be 461: {}",
            responses[2]
        );
        assert!(
            responses[3].starts_with("RTSP/1.0 200"),
            "audio SETUP on a distinct channel must succeed: {}",
            responses[3]
        );
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn player_audio_setup_without_cached_aac_config_is_404() {
        let (bind, shutdown, task) = plain_rtsp_server().await;
        // Audio track (streamid=1): refused, because no AAC config is cached.
        let audio = rtsp_exchange(
            bind,
            "SETUP rtsp://127.0.0.1/live/cam/streamid=1 RTSP/1.0\r\n\
             CSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=2-3\r\n\r\n",
        )
        .await;
        assert!(audio.starts_with("RTSP/1.0 404"), "unexpected: {audio}");
        // Video track still sets up normally.
        let video = rtsp_exchange(
            bind,
            "SETUP rtsp://127.0.0.1/live/cam/streamid=0 RTSP/1.0\r\n\
             CSeq: 3\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
        )
        .await;
        assert!(video.starts_with("RTSP/1.0 200"), "unexpected: {video}");
        shutdown.cancel();
        let _ = task.await;
    }

    // ── Gated DESCRIBE/SETUP (the fork change) ──────────────────────────────

    /// A minimal egress gate: allow only the `cam` stream with the token
    /// `sekret`. Mirrors the host's per-app toggle + token check.
    fn test_gate(secret: &str) -> EgressGate {
        let secret = secret.to_string();
        Arc::new(move |key, token, _peer| {
            let secret = secret.clone();
            Box::pin(async move {
                key.stream_id.as_str() == "cam" && token.as_deref() == Some(secret.as_str())
            })
        })
    }

    /// Start a gated plaintext RTSP server over a live `live/cam` stream that
    /// has a cached AAC config, so DESCRIBE advertises both tracks.
    async fn gated_rtsp_server() -> (
        SocketAddr,
        tokio_util::sync::CancellationToken,
        tokio::task::JoinHandle<crate::Result<()>>,
    ) {
        use crate::frame::FrameFlags;

        let engine = crate::Engine::builder()
            .application(crate::AppSpec::new("live").gop_cache(8))
            .build();
        let handle = crate::PublishRegistry::start_publish(
            engine.as_ref(),
            &crate::StreamKey::new("live", "cam"),
        )
        .await
        .unwrap();
        let mut cfg =
            MediaFrame::new_audio(0, bytes::Bytes::from_static(&[0x11, 0x90]), CodecId::AAC);
        cfg.flags |= FrameFlags::CONFIG;
        handle.publish_frame(cfg).unwrap();

        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = probe.local_addr().unwrap();
        drop(probe);

        let rtsp = RtspServer::new(
            engine.clone(),
            crate::inbound::IngestContext::new(engine.clone()),
            bind,
        )
        .with_gate(test_gate("sekret"));
        let shutdown = CancellationToken::new();
        let run_shutdown = shutdown.clone();
        let task = tokio::spawn(async move { rtsp.run(run_shutdown).await });

        let mut up = false;
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(bind).await.is_ok() {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(up, "gated rtsp listener did not bind");
        (bind, shutdown, task)
    }

    /// Read one RTSP response (head + any `Content-Length` body) from `sock`.
    async fn read_rtsp_response(sock: &mut tokio::net::TcpStream) -> String {
        use tokio::io::AsyncReadExt;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        let header_end = loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                return String::from_utf8_lossy(&out).into_owned();
            }
            out.extend_from_slice(&buf[..n]);
            if let Some(pos) = find_double_crlf(&out) {
                break pos;
            }
        };
        let head = String::from_utf8_lossy(&out[..header_end]);
        let want = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if name.eq_ignore_ascii_case("content-length") {
                    value.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        while out.len() < header_end + want {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// Open one connection and send `requests`, reading one response each.
    async fn rtsp_conversation(bind: SocketAddr, requests: &[&str]) -> Vec<String> {
        use tokio::io::AsyncWriteExt;
        let mut sock = tokio::net::TcpStream::connect(bind).await.unwrap();
        let mut responses = Vec::with_capacity(requests.len());
        for req in requests {
            sock.write_all(req.as_bytes()).await.unwrap();
            responses.push(read_rtsp_response(&mut sock).await);
        }
        responses
    }

    async fn rtsp_exchange(bind: SocketAddr, req: &str) -> String {
        rtsp_conversation(bind, &[req])
            .await
            .into_iter()
            .next()
            .unwrap()
    }

    #[tokio::test]
    async fn describe_without_credentials_is_401_and_leaks_no_sdp() {
        let (bind, shutdown, task) = gated_rtsp_server().await;
        let resp = rtsp_exchange(
            bind,
            "DESCRIBE rtsp://127.0.0.1/live/cam RTSP/1.0\r\n\
             CSeq: 1\r\nAccept: application/sdp\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("RTSP/1.0 401"), "unexpected: {resp}");
        assert!(
            resp.contains("WWW-Authenticate: Basic realm=\"screen-spy\""),
            "missing Basic challenge: {resp}"
        );
        for leaked in ["v=", "m=video", "m=audio", "a=rtpmap"] {
            assert!(!resp.contains(leaked), "leaked {leaked}: {resp}");
        }
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn describe_with_wrong_token_is_401() {
        let (bind, shutdown, task) = gated_rtsp_server().await;
        let resp = rtsp_exchange(
            bind,
            "DESCRIBE rtsp://127.0.0.1/live/cam?token=wrong RTSP/1.0\r\n\
             CSeq: 1\r\nAccept: application/sdp\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("RTSP/1.0 401"), "unexpected: {resp}");
        assert!(!resp.contains("m=video"), "leaked SDP: {resp}");
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn describe_with_right_token_returns_both_tracks() {
        use base64::Engine as _;
        let (bind, shutdown, task) = gated_rtsp_server().await;
        let creds = BASE64.encode("cam:sekret");
        let req = format!(
            "DESCRIBE rtsp://127.0.0.1/live/cam RTSP/1.0\r\n\
             CSeq: 1\r\nAccept: application/sdp\r\nAuthorization: Basic {creds}\r\n\r\n"
        );
        let resp = rtsp_exchange(bind, &req).await;
        assert!(resp.starts_with("RTSP/1.0 200"), "unexpected: {resp}");
        assert!(resp.contains("m=video"), "no video track: {resp}");
        assert!(resp.contains("m=audio"), "no audio track: {resp}");
        assert!(
            resp.contains("a=rtpmap:97 MPEG4-GENERIC"),
            "no AAC rtpmap: {resp}"
        );
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn setup_without_credentials_is_401() {
        let (bind, shutdown, task) = gated_rtsp_server().await;
        let resp = rtsp_exchange(
            bind,
            "SETUP rtsp://127.0.0.1/live/cam/streamid=0 RTSP/1.0\r\n\
             CSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n\r\n",
        )
        .await;
        assert!(resp.starts_with("RTSP/1.0 401"), "unexpected: {resp}");
        assert!(
            resp.contains("WWW-Authenticate: Basic realm=\"screen-spy\""),
            "missing Basic challenge: {resp}"
        );
        shutdown.cancel();
        let _ = task.await;
    }

    #[tokio::test]
    async fn publisher_setup_after_announce_is_not_gated() {
        let (bind, shutdown, task) = gated_rtsp_server().await;
        let responses = rtsp_conversation(
            bind,
            &[
                "ANNOUNCE rtsp://127.0.0.1/live/cam RTSP/1.0\r\n\
                 CSeq: 1\r\nContent-Length: 0\r\n\r\n",
                "SETUP rtsp://127.0.0.1/live/cam/streamid=0 RTSP/1.0\r\n\
                 CSeq: 2\r\nTransport: RTP/AVP/TCP;unicast;interleaved=0-1;mode=record\r\n\r\n",
            ],
        )
        .await;
        assert!(
            responses[0].starts_with("RTSP/1.0 200"),
            "unexpected ANNOUNCE: {}",
            responses[0]
        );
        assert!(
            responses[1].starts_with("RTSP/1.0 200"),
            "publisher SETUP was gated: {}",
            responses[1]
        );
        shutdown.cancel();
        let _ = task.await;
    }
}
