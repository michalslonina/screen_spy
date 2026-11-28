//! A working **RTMP** [`InboundProtocol`](crate::InboundProtocol): publish
//! (ingest) and play (egress) over the real Adobe wire protocol.
//!
//! This is the crate's **reference implementation** of the
//! [multi-protocol ingestion architecture](crate::inbound) — a real, end-to-end
//! template for the shape an RTSP, SRT, or WHIP worker would take.
//!
//! Gated behind the `rtmp` feature. This is not a stub over the generic TCP
//! accept loop — it performs the simple handshake, reassembles the chunk stream,
//! decodes AMF0 commands, and bridges FLV audio/video tags to the engine's
//! lock-free bus:
//!
//! * **Publish** — `connect` → `createStream` → `publish` brings up a
//!   [`StreamHandle`] via [`PublishRegistry::start_publish`]. Incoming AVC NALUs
//!   are converted to Annex-B (keyframes self-contained with SPS/PPS) and AAC to
//!   ADTS, then pushed through [`StreamHandle::publish_frame`] — so the GOP cache,
//!   QoS counters, and any [`Muxer`](crate::packager::Muxer) (e.g.
//!   [`MpegTsMuxer`](crate::packager::MpegTsMuxer)) work unchanged.
//! * **Play** — `play` resolves an existing stream, replays the cached configs +
//!   current GOP for an instant start, then forwards live frames as FLV tags.
//!
//! ```no_run
//! # async fn demo() -> arcly_stream::Result<()> {
//! use arcly_stream::prelude::*;
//! use arcly_stream::protocol::rtmp::RtmpHandler;
//!
//! let engine = Engine::builder()
//!     .application(AppSpec::new("live").gop_cache(120))
//!     .build();
//! // `.with_playback` enables `play`; `Arc<Engine>` coerces to both registry traits.
//! let handler = RtmpHandler::new("0.0.0.0:1935".parse().unwrap())
//!     .with_playback(engine.clone());
//! // Publish to rtmp://host/live/<stream>, play from the same URL.
//! engine.serve(vec![Box::new(handler)], CancellationToken::new()).await
//! # }
//! ```

mod amf;
mod chunk;
mod flv;
mod handshake;
mod relay;

pub use relay::RtmpRelay;

use crate::auth::{token_from_query, Credentials, EgressGate};
use crate::bus::{PlaybackRegistry, PublishRegistry, StreamHandle};
use crate::{MediaFrame, Result, StreamError, StreamKey};
use amf::Amf0Value;
use async_trait::async_trait;
use chunk::{ChunkReader, ChunkWriter, RtmpMessage};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// Extract a `token=…` value from an RTMP stream name's query
/// (`name?token=xxx&…`). Returns `None` when absent. The publish token rides
/// here because RTMP has no separate credential field; OBS forwards the full
/// stream key verbatim.
fn stream_token_of(name: Option<&Amf0Value>) -> Option<String> {
    crate::auth::token_from_query(name.and_then(Amf0Value::as_str)?)
}

/// Default RTMP port.
pub const DEFAULT_RTMP_PORT: u16 = 1935;
/// Chunk size the server announces to peers (larger than the 128-byte default
/// reduces per-chunk header overhead on the media path).
const OUT_CHUNK_SIZE: usize = 4096;

// RTMP message type ids.
const MSG_SET_CHUNK_SIZE: u8 = 1;
const MSG_ACK: u8 = 3;
const MSG_USER_CONTROL: u8 = 4;
const MSG_WINDOW_ACK_SIZE: u8 = 5;
const MSG_SET_PEER_BANDWIDTH: u8 = 6;
const MSG_AUDIO: u8 = 8;
const MSG_VIDEO: u8 = 9;
const MSG_DATA_AMF3: u8 = 15;
const MSG_DATA_AMF0: u8 = 18;
const MSG_COMMAND_AMF3: u8 = 17;
const MSG_COMMAND_AMF0: u8 = 20;

// Chunk-stream ids we emit on.
const CSID_CONTROL: u8 = 2;
const CSID_COMMAND: u8 = 3;
const CSID_AUDIO: u8 = 4;
const CSID_VIDEO: u8 = 6;

/// The message stream id assigned to every published/played stream. RTMP allows
/// many; one per connection is sufficient for a live origin.
const STREAM_ID: u32 = 1;

/// RTMP protocol handler. One instance serves an address; each connection is an
/// independent publish or play session.
///
/// Publish (ingest) works through the [`InboundProtocol`](crate::InboundProtocol)
/// contract alone — the [`IngestContext`](crate::inbound::IngestContext) handed to
/// [`serve`](crate::InboundProtocol::serve) carries the publish registry. Play
/// (egress) additionally needs read access to live streams, which the ingest
/// context does not provide, so supply a [`PlaybackRegistry`] via
/// [`with_playback`](Self::with_playback) (the bundled [`Engine`](crate::Engine)
/// implements both). Without it, `play` requests are answered with a failure status.
pub struct RtmpHandler {
    addr: SocketAddr,
    max_connections: usize,
    playback: Option<Arc<dyn PlaybackRegistry>>,
    gate: Option<EgressGate>,
    tls: Option<Arc<rustls::ServerConfig>>,
}

impl RtmpHandler {
    /// Create a handler bound to `addr` (typically `0.0.0.0:1935`).
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            max_connections: 1024,
            playback: None,
            gate: None,
            tls: None,
        }
    }

    /// Serve **RTMPS** (RTMP over TLS) instead of plaintext RTMP on this port.
    /// The TLS handshake is always attempted first; plaintext RTMP bytes on the
    /// port are refused rather than silently downgraded.
    pub fn with_tls(mut self, config: Arc<rustls::ServerConfig>) -> Self {
        self.tls = Some(config);
        self
    }

    /// Cap the number of concurrent connections (default 1024).
    pub fn max_connections(mut self, max: usize) -> Self {
        self.max_connections = max;
        self
    }

    /// Enable `play` (egress) by providing a [`PlaybackRegistry`] to resolve live
    /// streams from. Pass the same engine you publish into.
    pub fn with_playback(mut self, playback: Arc<dyn PlaybackRegistry>) -> Self {
        self.playback = Some(playback);
        self
    }

    /// Gate `play` (egress) requests through `gate` — e.g. a per-app egress
    /// toggle plus a play token carried in the play stream name's query
    /// (`play?token=…`). Without a gate, playback is open (any client may pull a
    /// live stream once [`with_playback`](Self::with_playback) is set). Mirrors
    /// the RTSP/SRT server egress gate.
    pub fn with_gate(mut self, gate: EgressGate) -> Self {
        self.gate = Some(gate);
        self
    }
}

/// `RtmpHandler` is the **reference [`InboundProtocol`](crate::InboundProtocol)
/// implementation**: a real-world template for the multi-protocol ingestion
/// architecture. It owns a TCP listener via
/// [`run_tcp_ingest_server`](crate::protocol::run_tcp_ingest_server), performs the
/// RTMP handshake per connection, and bridges FLV AVC/AAC onto the bus through the
/// [`IngestContext`](crate::inbound::IngestContext)'s registry — exactly the shape
/// an RTSP, SRT, or WHIP worker would take.
#[async_trait]
impl crate::inbound::InboundProtocol for RtmpHandler {
    fn name(&self) -> &'static str {
        "rtmp"
    }

    async fn serve(
        &self,
        ctx: crate::inbound::IngestContext,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let scheme = if self.tls.is_some() { "rtmps" } else { "rtmp" };
        info!(addr = %self.addr, %scheme, "rtmp handler listening");
        // Per-connection sessions own their own multi-stream state machine, so
        // the handler talks to the registry directly rather than a single
        // PublishSession; the ergonomic session path is shown in the
        // `custom_protocol_plugin` example.
        let registry = Arc::clone(ctx.registry());
        let playback = self.playback.clone();
        let gate = self.gate.clone();
        let tls = self.tls.clone();
        crate::protocol::run_tcp_ingest_server(
            self.addr,
            self.max_connections,
            shutdown,
            move |sock, peer| {
                let registry = Arc::clone(&registry);
                let playback = playback.clone();
                let gate = gate.clone();
                let tls = tls.clone();
                async move {
                    match tls {
                        Some(config) => {
                            let acceptor = tokio_rustls::TlsAcceptor::from(config);
                            match acceptor.accept(sock).await {
                                Ok(tls) => {
                                    if let Err(e) =
                                        handle_connection(tls, peer, registry, playback, gate).await
                                    {
                                        warn!(%peer, error = %e, "rtmps session ended with error");
                                    }
                                }
                                Err(e) => {
                                    debug!(%peer, error = %e, "rtmps handshake failed");
                                }
                            }
                        }
                        None => {
                            if let Err(e) =
                                handle_connection(sock, peer, registry, playback, gate).await
                            {
                                warn!(%peer, error = %e, "rtmp session ended with error");
                            }
                        }
                    }
                }
            },
        )
        .await
    }
}

/// Handshake, split the socket, and run the session state machine.
async fn handle_connection<S>(
    mut sock: S,
    peer: SocketAddr,
    registry: Arc<dyn PublishRegistry>,
    playback: Option<Arc<dyn PlaybackRegistry>>,
    gate: Option<EgressGate>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    handshake::accept(&mut sock).await?;
    debug!(%peer, "rtmp handshake complete");
    let (read_half, write_half) = tokio::io::split(sock);
    let mut session = Session::new(
        ChunkReader::new(read_half),
        ChunkWriter::new(write_half),
        registry,
        playback,
        gate,
        Some(peer),
    );
    session.run().await
}

/// The decoded role of a session, determined by the first `publish`/`play` command.
#[derive(PartialEq)]
enum Role {
    Pending,
    Publishing,
    Playing,
}

/// Per-connection RTMP session state.
struct Session<R, W> {
    reader: ChunkReader<R>,
    writer: ChunkWriter<W>,
    registry: Arc<dyn PublishRegistry>,
    playback: Option<Arc<dyn PlaybackRegistry>>,
    gate: Option<EgressGate>,
    /// The connecting peer, handed to the egress gate for token IP-binding.
    peer: Option<SocketAddr>,
    app: Option<String>,
    role: Role,
    publish_key: Option<StreamKey>,
    handle: Option<StreamHandle>,
    avc: Option<flv::AvcConfig>,
    aac: Option<flv::AudioConfig>,
    /// Egress: whether an AAC sequence header has been sent to a play client yet.
    audio_seq_sent: bool,
    stop: bool,
}

impl<R, W> Session<R, W>
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    fn new(
        reader: ChunkReader<R>,
        writer: ChunkWriter<W>,
        registry: Arc<dyn PublishRegistry>,
        playback: Option<Arc<dyn PlaybackRegistry>>,
        gate: Option<EgressGate>,
        peer: Option<SocketAddr>,
    ) -> Self {
        Self {
            reader,
            writer,
            registry,
            playback,
            gate,
            peer,
            app: None,
            role: Role::Pending,
            publish_key: None,
            handle: None,
            avc: None,
            aac: None,
            audio_seq_sent: false,
            stop: false,
        }
    }

    /// Drive the session to completion, releasing the publish slot on exit.
    async fn run(&mut self) -> Result<()> {
        let result = self.event_loop().await;
        if let Some(key) = self.publish_key.take() {
            let _ = self.registry.end_publish(&key).await;
        }
        match result {
            Ok(()) => Ok(()),
            Err(e) if is_disconnect(&e) => Ok(()),
            Err(e) => Err(e),
        }
    }

    async fn event_loop(&mut self) -> Result<()> {
        while !self.stop {
            let msg = self.reader.read_message().await?;
            self.process(msg).await?;
        }
        Ok(())
    }

    async fn process(&mut self, msg: RtmpMessage) -> Result<()> {
        match msg.type_id {
            MSG_SET_CHUNK_SIZE => {
                if let Ok(b) = <[u8; 4]>::try_from(&msg.payload[..msg.payload.len().min(4)]) {
                    self.reader.set_chunk_size(u32::from_be_bytes(b) as usize);
                }
            }
            MSG_COMMAND_AMF0 => self.handle_command(&msg.payload).await?,
            MSG_COMMAND_AMF3 => {
                // AMF3 command payloads are prefixed with a single 0x00 byte then
                // carry an AMF0 body in practice.
                self.handle_command(&msg.payload[1.min(msg.payload.len())..])
                    .await?
            }
            MSG_VIDEO if self.role == Role::Publishing => self.on_video(&msg)?,
            MSG_AUDIO if self.role == Role::Publishing => self.on_audio(&msg)?,
            MSG_DATA_AMF0 | MSG_DATA_AMF3 => { /* onMetaData — not required for transport */ }
            MSG_ACK | MSG_WINDOW_ACK_SIZE | MSG_SET_PEER_BANDWIDTH | MSG_USER_CONTROL => {}
            other => debug!(
                type_id = other,
                stream = msg.msg_stream_id,
                "ignoring RTMP message"
            ),
        }
        Ok(())
    }

    // ── Command channel (AMF0) ──────────────────────────────────────────────

    async fn handle_command(&mut self, payload: &[u8]) -> Result<()> {
        let values = amf::decode_all(payload);
        let Some(name) = values.first().and_then(Amf0Value::as_str) else {
            return Ok(());
        };
        let txn = values.get(1).and_then(Amf0Value::as_number).unwrap_or(0.0);
        match name {
            "connect" => self.on_connect(txn, values.get(2)).await,
            "createStream" => self.on_create_stream(txn).await,
            "publish" => self.on_publish(values.get(3)).await,
            "play" => self.on_play(values.get(3)).await,
            "releaseStream" | "FCPublish" | "FCUnpublish" | "deleteStream" | "closeStream"
            | "FCSubscribe" => Ok(()),
            other => {
                debug!(command = other, "unhandled RTMP command");
                Ok(())
            }
        }
    }

    async fn on_connect(&mut self, txn: f64, cmd_obj: Option<&Amf0Value>) -> Result<()> {
        let app = cmd_obj
            .and_then(|o| o.get("app"))
            .and_then(Amf0Value::as_str)
            .unwrap_or("")
            .split('?')
            .next()
            .unwrap_or("")
            .to_string();
        self.app = Some(app);

        // Window Ack Size, Set Peer Bandwidth, Set Chunk Size — protocol prelude.
        self.send_control(MSG_WINDOW_ACK_SIZE, &2_500_000u32.to_be_bytes())
            .await?;
        let mut bw = Vec::from(2_500_000u32.to_be_bytes());
        bw.push(2); // limit type: dynamic
        self.send_control(MSG_SET_PEER_BANDWIDTH, &bw).await?;
        self.send_control(MSG_SET_CHUNK_SIZE, &(OUT_CHUNK_SIZE as u32).to_be_bytes())
            .await?;
        self.writer.set_chunk_size(OUT_CHUNK_SIZE);

        let props = amf::object(vec![
            ("fmsVer", amf::string("FMS/3,0,1,123")),
            ("capabilities", Amf0Value::Number(31.0)),
        ]);
        let info = amf::object(vec![
            ("level", amf::string("status")),
            ("code", amf::string("NetConnection.Connect.Success")),
            ("description", amf::string("Connection succeeded.")),
            ("objectEncoding", Amf0Value::Number(0.0)),
        ]);
        self.send_command(
            0,
            &[amf::string("_result"), Amf0Value::Number(txn), props, info],
        )
        .await
    }

    async fn on_create_stream(&mut self, txn: f64) -> Result<()> {
        self.send_command(
            0,
            &[
                amf::string("_result"),
                Amf0Value::Number(txn),
                Amf0Value::Null,
                Amf0Value::Number(STREAM_ID as f64),
            ],
        )
        .await
    }

    async fn on_publish(&mut self, name: Option<&Amf0Value>) -> Result<()> {
        let key = self.stream_key(name)?;
        // The publish token rides in the stream key's query (`name?token=…`),
        // which OBS sends verbatim. Authorize *before* claiming a slot so a bad
        // token is rejected at admission, not killed reactively after ingest.
        let mut creds = match stream_token_of(name) {
            Some(t) => Credentials::token(t),
            None => Credentials::default(),
        };
        // Carry the peer so admission can bind a signed publish token to the
        // publisher's IP when the app enables it.
        creds.addr = self.peer;
        let handle = self.registry.start_publish_checked(&key, &creds).await?;
        info!(stream = %key, "rtmp publish started");
        self.handle = Some(handle);
        self.publish_key = Some(key);
        self.role = Role::Publishing;
        self.send_status("status", "NetStream.Publish.Start", "Publishing started.")
            .await
    }

    async fn on_play(&mut self, name: Option<&Amf0Value>) -> Result<()> {
        let key = self.stream_key(name)?;
        let Some(playback) = self.playback.clone() else {
            self.send_status("error", "NetStream.Play.Failed", "Playback not enabled.")
                .await?;
            self.stop = true;
            return Ok(());
        };
        // Egress gate: the per-app play toggle plus a play token, when configured,
        // carried in the play stream name's query (`play?token=…`). A `None` gate
        // means open playback. A rejected request fails cleanly like a missing
        // stream rather than leaking whether the stream exists.
        if let Some(gate) = self.gate.clone() {
            let token = name.and_then(Amf0Value::as_str).and_then(token_from_query);
            if !gate(key.clone(), token, self.peer).await {
                self.send_status("error", "NetStream.Play.Failed", "Playback not authorized.")
                    .await?;
                self.stop = true;
                return Ok(());
            }
        }
        let handle = playback.get_stream(&key)?;
        info!(stream = %key, "rtmp play started");
        self.role = Role::Playing;

        // StreamBegin user-control event, then the play status events.
        let mut begin = Vec::from(0u16.to_be_bytes()); // event type 0 = StreamBegin
        begin.extend_from_slice(&STREAM_ID.to_be_bytes());
        self.send_control(MSG_USER_CONTROL, &begin).await?;
        self.send_status("status", "NetStream.Play.Reset", "Playing and resetting.")
            .await?;
        self.send_status("status", "NetStream.Play.Start", "Started playing.")
            .await?;

        self.serve_play(handle).await?;
        self.stop = true;
        Ok(())
    }

    // ── Publish: FLV tag → MediaFrame ───────────────────────────────────────

    fn on_video(&mut self, msg: &RtmpMessage) -> Result<()> {
        let Some(header) = flv::parse_video_header(&msg.payload) else {
            return Ok(()); // non-AVC video, ignored
        };
        let body = &msg.payload[header.body_offset..];
        let ts = msg.timestamp as i64;

        if header.avc_packet_type == flv::PKT_SEQUENCE_HEADER {
            let cfg = flv::AvcConfig::parse(body)
                .ok_or_else(|| StreamError::protocol("bad AVCDecoderConfigurationRecord"))?;
            let mut frame =
                MediaFrame::new_video(ts, ts, cfg.to_annexb(), crate::CodecId::H264, false);
            frame.flags |= crate::FrameFlags::CONFIG;
            self.avc = Some(cfg);
            self.publish(frame);
        } else if header.avc_packet_type == flv::PKT_RAW {
            let Some(cfg) = self.avc.as_ref() else {
                return Ok(()); // NALUs before the sequence header; drop
            };
            let annexb = cfg
                .avcc_to_annexb(body, header.is_keyframe)
                .ok_or_else(|| StreamError::protocol("malformed AVCC NAL"))?;
            let pts = ts + header.composition_time as i64;
            let frame =
                MediaFrame::new_video(pts, ts, annexb, crate::CodecId::H264, header.is_keyframe);
            self.publish(frame);
        }
        Ok(())
    }

    fn on_audio(&mut self, msg: &RtmpMessage) -> Result<()> {
        let payload = &msg.payload;
        let Some(&b0) = payload.first() else {
            return Ok(());
        };
        if b0 >> 4 != flv::AUDIO_FORMAT_AAC {
            return Ok(()); // non-AAC audio, ignored
        }
        let aac_packet_type = *payload.get(1).unwrap_or(&0);
        let body = &payload[2.min(payload.len())..];
        let ts = msg.timestamp as i64;

        if aac_packet_type == flv::PKT_SEQUENCE_HEADER {
            let cfg = flv::AudioConfig::parse(body)
                .ok_or_else(|| StreamError::protocol("bad AudioSpecificConfig"))?;
            self.aac = Some(cfg);
            let mut frame =
                MediaFrame::new_audio(ts, bytes::Bytes::copy_from_slice(body), crate::CodecId::AAC);
            frame.flags |= crate::FrameFlags::CONFIG;
            self.publish(frame);
        } else if let Some(cfg) = self.aac.as_ref() {
            let adts = cfg.to_adts(body);
            self.publish(MediaFrame::new_audio(ts, adts, crate::CodecId::AAC));
        }
        Ok(())
    }

    fn publish(&self, frame: MediaFrame) {
        if let Some(handle) = self.handle.as_ref() {
            let _ = handle.publish_frame(frame);
        }
    }

    // ── Play: MediaFrame → FLV tag ──────────────────────────────────────────

    async fn serve_play(&mut self, handle: StreamHandle) -> Result<()> {
        // Instant start: replay cached configs + current GOP, then go live.
        for frame in handle.replay_buffer() {
            self.send_media(&frame).await?;
        }
        let mut sub = handle.subscribe_resilient();
        while let Some(frame) = sub.recv().await {
            self.send_media(&frame).await?;
        }
        Ok(())
    }

    async fn send_media(&mut self, frame: &MediaFrame) -> Result<()> {
        let is_config = frame.flags.contains(crate::FrameFlags::CONFIG);
        match frame.codec {
            crate::CodecId::H264 => {
                let ts = frame.dts.max(0) as u32;
                let tag = if is_config {
                    let cfg = annexb_to_avc_config(&frame.data);
                    flv::build_video_tag(false, flv::PKT_SEQUENCE_HEADER, 0, &cfg.to_avc_record())
                } else {
                    let avcc = crate::codec::h264::annexb_to_avcc(&frame.data);
                    let cts = (frame.pts - frame.dts) as i32;
                    flv::build_video_tag(frame.is_keyframe(), flv::PKT_RAW, cts, &avcc)
                };
                self.writer
                    .write_message(CSID_VIDEO, MSG_VIDEO, ts, STREAM_ID, &tag)
                    .await
            }
            crate::CodecId::AAC => {
                let ts = frame.pts.max(0) as u32;
                if is_config {
                    self.audio_seq_sent = true;
                    let tag = flv::build_audio_tag(flv::PKT_SEQUENCE_HEADER, &frame.data);
                    return self
                        .writer
                        .write_message(CSID_AUDIO, MSG_AUDIO, ts, STREAM_ID, &tag)
                        .await;
                }
                // A play client needs the AAC sequence header before raw frames.
                // If the source provided no config frame, synthesize one from the
                // ADTS header so egress is self-sufficient from any AAC source.
                if !self.audio_seq_sent {
                    if let Some(cfg) = flv::AudioConfig::from_adts(&frame.data) {
                        let seq = flv::build_audio_tag(flv::PKT_SEQUENCE_HEADER, &cfg.to_asc());
                        self.writer
                            .write_message(CSID_AUDIO, MSG_AUDIO, ts, STREAM_ID, &seq)
                            .await?;
                        self.audio_seq_sent = true;
                    }
                }
                // Engine stores ADTS; strip the 7-byte header back to raw AAC.
                let raw = frame.data.get(7..).unwrap_or(&[]);
                let tag = flv::build_audio_tag(flv::PKT_RAW, raw);
                self.writer
                    .write_message(CSID_AUDIO, MSG_AUDIO, ts, STREAM_ID, &tag)
                    .await
            }
            _ => Ok(()), // only H.264 + AAC are carried over RTMP
        }
    }

    // ── Low-level senders ───────────────────────────────────────────────────

    /// Resolve the [`StreamKey`] for this session from a publish/play stream name.
    fn stream_key(&self, name: Option<&Amf0Value>) -> Result<StreamKey> {
        let app = self
            .app
            .clone()
            .ok_or_else(|| StreamError::protocol("stream command before connect"))?;
        let stream = name
            .and_then(Amf0Value::as_str)
            .ok_or_else(|| StreamError::protocol("missing stream name"))?
            .split('?')
            .next()
            .unwrap_or("")
            .to_string();
        Ok(StreamKey::new(app, stream))
    }

    async fn send_control(&mut self, type_id: u8, payload: &[u8]) -> Result<()> {
        self.writer
            .write_message(CSID_CONTROL, type_id, 0, 0, payload)
            .await
    }

    async fn send_command(&mut self, msg_stream_id: u32, values: &[Amf0Value]) -> Result<()> {
        let mut buf = bytes::BytesMut::new();
        for v in values {
            v.encode(&mut buf);
        }
        self.writer
            .write_message(CSID_COMMAND, MSG_COMMAND_AMF0, 0, msg_stream_id, &buf)
            .await
    }

    async fn send_status(&mut self, level: &str, code: &str, description: &str) -> Result<()> {
        let info = amf::object(vec![
            ("level", amf::string(level)),
            ("code", amf::string(code)),
            ("description", amf::string(description)),
        ]);
        self.send_command(
            STREAM_ID,
            &[
                amf::string("onStatus"),
                Amf0Value::Number(0.0),
                Amf0Value::Null,
                info,
            ],
        )
        .await
    }
}

/// Split an Annex-B SPS/PPS access unit into an [`flv::AvcConfig`] for egress.
fn annexb_to_avc_config(annexb: &[u8]) -> flv::AvcConfig {
    let mut cfg = flv::AvcConfig {
        nal_length_size: 4,
        ..Default::default()
    };
    for nal in crate::codec::h264::iter_nals_annexb(annexb) {
        match nal.first().map(|b| b & 0x1F) {
            Some(7) => cfg.sps.push(nal.to_vec()),
            Some(8) => cfg.pps.push(nal.to_vec()),
            _ => {}
        }
    }
    cfg
}

/// Whether an error is a benign peer disconnect (vs. a real protocol fault).
fn is_disconnect(e: &StreamError) -> bool {
    matches!(e, StreamError::Io(io) if matches!(
        io.kind(),
        std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionAborted
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppSpec, Engine};
    use bytes::Bytes;

    /// A keyframe AVCC NAL: 4-byte length + IDR slice bytes.
    fn avcc_idr() -> Vec<u8> {
        let slice = [0x65u8, 0x88, 0x84, 0x00];
        let mut v = (slice.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(&slice);
        v
    }

    fn avc_decoder_config() -> Vec<u8> {
        let sps = [0x67u8, 0x42, 0x00, 0x1F, 0xAA];
        let pps = [0x68u8, 0xCE, 0x3C, 0x80];
        let mut r = vec![1, sps[1], sps[2], sps[3], 0xFF, 0xE1];
        r.extend_from_slice(&(sps.len() as u16).to_be_bytes());
        r.extend_from_slice(&sps);
        r.push(1);
        r.extend_from_slice(&(pps.len() as u16).to_be_bytes());
        r.extend_from_slice(&pps);
        r
    }

    /// Build a session whose writer discards output and whose reader is empty,
    /// publishing into a freshly registered engine stream.
    async fn publishing_session() -> (Session<tokio::io::Empty, tokio::io::Sink>, Arc<Engine>) {
        let engine = Engine::builder()
            .application(AppSpec::new("live").gop_cache(64))
            .build();
        let key = StreamKey::new("live", "cam");
        let handle = engine.start_publish(&key).await.unwrap();

        let mut session = Session::new(
            ChunkReader::new(tokio::io::empty()),
            ChunkWriter::new(tokio::io::sink()),
            engine.clone(),
            Some(engine.clone()),
            None,
            None,
        );
        session.app = Some("live".into());
        session.handle = Some(handle);
        session.role = Role::Publishing;
        (session, engine)
    }

    #[tokio::test]
    async fn publish_video_seq_header_then_keyframe_reaches_gop_cache() {
        let (mut session, _engine) = publishing_session().await;

        // 1) AVC sequence header → cached video config (Annex-B SPS/PPS).
        let seq = flv::build_video_tag(false, flv::PKT_SEQUENCE_HEADER, 0, &avc_decoder_config());
        session
            .on_video(&RtmpMessage {
                type_id: MSG_VIDEO,
                timestamp: 0,
                msg_stream_id: STREAM_ID,
                payload: seq,
            })
            .unwrap();

        // 2) Keyframe NALU → GOP-anchoring frame, self-contained with SPS/PPS.
        let kf = flv::build_video_tag(true, flv::PKT_RAW, 0, &avcc_idr());
        session
            .on_video(&RtmpMessage {
                type_id: MSG_VIDEO,
                timestamp: 40,
                msg_stream_id: STREAM_ID,
                payload: kf,
            })
            .unwrap();

        let handle = session.handle.as_ref().unwrap();
        let (vcfg, _) = handle.cached_configs();
        let vcfg = vcfg.expect("video config cached");
        assert!(vcfg.flags.contains(crate::FrameFlags::CONFIG));
        // Config is Annex-B SPS then PPS.
        assert_eq!(&vcfg.data[..5], &[0, 0, 0, 1, 0x67]);

        // The keyframe is present in the replay buffer and starts with SPS (params
        // were prepended so a player can start decoding immediately).
        let replay = handle.replay_buffer();
        let key = replay
            .iter()
            .find(|f| f.is_keyframe())
            .expect("keyframe in GOP");
        assert_eq!(&key.data[..5], &[0, 0, 0, 1, 0x67]);
    }

    #[tokio::test]
    async fn publish_aac_builds_adts_frames() {
        let (mut session, _engine) = publishing_session().await;
        // AudioSpecificConfig: AAC-LC, 44.1 kHz, stereo → bytes 0x12 0x10.
        let asc = [0x12u8, 0x10];
        let seq = flv::build_audio_tag(flv::PKT_SEQUENCE_HEADER, &asc);
        session
            .on_audio(&RtmpMessage {
                type_id: MSG_AUDIO,
                timestamp: 0,
                msg_stream_id: STREAM_ID,
                payload: seq,
            })
            .unwrap();

        let raw = flv::build_audio_tag(flv::PKT_RAW, &[0x01, 0x02, 0x03]);
        session
            .on_audio(&RtmpMessage {
                type_id: MSG_AUDIO,
                timestamp: 23,
                msg_stream_id: STREAM_ID,
                payload: raw,
            })
            .unwrap();

        // Subscribe after the fact: the cached audio config is the raw ASC.
        let handle = session.handle.as_ref().unwrap();
        let (_, acfg) = handle.cached_configs();
        assert_eq!(&acfg.unwrap().data[..], &asc);
    }

    #[tokio::test]
    async fn full_publish_session_drives_real_chunk_reader() {
        use tokio::io::AsyncReadExt;

        let engine = Engine::builder()
            .application(AppSpec::new("live").gop_cache(64))
            .build();

        // Real TCP loopback so the client can half-close (FIN) its write side while
        // still draining the server's control responses — exactly how OBS/FFmpeg
        // behave. The session's post-handshake event loop is driven directly.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let engine_for_server = engine.clone();
        let server = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.unwrap();
            let (r, w) = sock.into_split();
            let mut session = Session::new(
                ChunkReader::new(r),
                ChunkWriter::new(w),
                engine_for_server,
                None,
                None,
                None,
            );
            session.run().await.unwrap(); // EOF on client FIN → Ok
            let handle = session.handle.as_ref().expect("publish handle");
            let has_config = handle.cached_configs().0.is_some();
            let has_keyframe = handle.replay_buffer().iter().any(|f| f.is_keyframe());
            (has_config, has_keyframe)
        });

        let client = tokio::spawn(async move {
            let stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let (mut read_half, write_half) = stream.into_split();
            // Drain server→client responses so its writes never fail.
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = read_half.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                }
            });

            let cmd = |values: &[Amf0Value]| {
                let mut b = bytes::BytesMut::new();
                for v in values {
                    v.encode(&mut b);
                }
                b
            };
            let mut w = ChunkWriter::new(write_half);
            let connect = cmd(&[
                amf::string("connect"),
                Amf0Value::Number(1.0),
                amf::object(vec![("app", amf::string("live"))]),
            ]);
            w.write_message(CSID_COMMAND, MSG_COMMAND_AMF0, 0, 0, &connect)
                .await
                .unwrap();
            let create = cmd(&[
                amf::string("createStream"),
                Amf0Value::Number(2.0),
                Amf0Value::Null,
            ]);
            w.write_message(CSID_COMMAND, MSG_COMMAND_AMF0, 0, 0, &create)
                .await
                .unwrap();
            let publish = cmd(&[
                amf::string("publish"),
                Amf0Value::Number(3.0),
                Amf0Value::Null,
                amf::string("cam"),
                amf::string("live"),
            ]);
            w.write_message(CSID_COMMAND, MSG_COMMAND_AMF0, 0, 0, &publish)
                .await
                .unwrap();

            // Media: AVC sequence header then a keyframe.
            let seq =
                flv::build_video_tag(false, flv::PKT_SEQUENCE_HEADER, 0, &avc_decoder_config());
            w.write_message(CSID_VIDEO, MSG_VIDEO, 0, STREAM_ID, &seq)
                .await
                .unwrap();
            let kf = flv::build_video_tag(true, flv::PKT_RAW, 0, &avcc_idr());
            w.write_message(CSID_VIDEO, MSG_VIDEO, 40, STREAM_ID, &kf)
                .await
                .unwrap();
            // Dropping the OwnedWriteHalf sends FIN — the server reader sees EOF.
        });

        client.await.unwrap();
        let (has_config, has_keyframe) = server.await.unwrap();
        assert!(has_config, "video config reached the engine over the wire");
        assert!(has_keyframe, "keyframe reached the GOP cache over the wire");
    }

    #[test]
    fn annexb_config_splits_sps_and_pps() {
        let annexb = Bytes::from_static(&[0, 0, 0, 1, 0x67, 0x42, 0x00, 1, 0, 0, 0, 1, 0x68, 0xCE]);
        let cfg = annexb_to_avc_config(&annexb);
        assert_eq!(cfg.sps.len(), 1);
        assert_eq!(cfg.pps.len(), 1);
        assert_eq!(cfg.sps[0][0] & 0x1F, 7);
        assert_eq!(cfg.pps[0][0] & 0x1F, 8);
    }

    #[tokio::test]
    async fn rtmps_completes_handshake_over_tls_and_refuses_plaintext() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio_util::sync::CancellationToken;

        const HANDSHAKE: usize = 1536;
        let (server_cfg, client_cfg) = crate::protocol::tls_test::pair();
        let engine = Engine::builder()
            .application(AppSpec::new("live").gop_cache(8))
            .build();

        // RtmpHandler::serve binds internally, so reserve a free port first.
        let probe = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bind = probe.local_addr().unwrap();
        drop(probe);

        let handler = RtmpHandler::new(bind).with_tls(server_cfg);
        let shutdown = CancellationToken::new();
        let serve_shutdown = shutdown.clone();
        let engine_for_serve = engine.clone();
        let task = tokio::spawn(async move {
            let _ = engine_for_serve
                .serve(vec![Box::new(handler)], serve_shutdown)
                .await;
        });

        let mut up = false;
        for _ in 0..100 {
            if tokio::net::TcpStream::connect(bind).await.is_ok() {
                up = true;
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        assert!(up, "rtmps listener did not bind");

        // RTMP simple handshake over TLS: C0 + C1, read S0 + S1 + S2, send C2.
        let connector = tokio_rustls::TlsConnector::from(client_cfg);
        let server_name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
        let tcp = tokio::net::TcpStream::connect(bind).await.unwrap();
        let mut tls = connector.connect(server_name, tcp).await.unwrap();
        tls.write_all(&[0x03]).await.unwrap(); // C0
        tls.write_all(&[0u8; HANDSHAKE]).await.unwrap(); // C1
        let mut s0 = [0u8; 1];
        tls.read_exact(&mut s0).await.unwrap();
        assert_eq!(s0[0], 0x03, "RTMPS S0 version");
        let mut s1 = [0u8; HANDSHAKE];
        tls.read_exact(&mut s1).await.unwrap();
        let mut s2 = [0u8; HANDSHAKE];
        tls.read_exact(&mut s2).await.unwrap();
        tls.write_all(&s1).await.unwrap(); // C2 echoes S1

        // A plaintext RTMP client on the TLS port must never receive S0.
        let mut plain = tokio::net::TcpStream::connect(bind).await.unwrap();
        plain.write_all(&[0x03]).await.unwrap();
        plain.write_all(&[0u8; HANDSHAKE]).await.unwrap();
        let mut first = [0u8; 1];
        // Closed or timed out without a response is also a refusal; only a
        // byte that is a valid RTMP S0 (0x03) proves plaintext was served.
        if let Ok(Ok(1)) =
            tokio::time::timeout(std::time::Duration::from_secs(2), plain.read(&mut first)).await
        {
            assert_ne!(first[0], 0x03, "plaintext RTMP reached the RTMPS handler");
        }

        shutdown.cancel();
        let _ = task.await;
    }
}
