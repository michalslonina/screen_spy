# Vendored arcly-stream fork

- Base: `arcly-stream` 0.8.3 from crates.io (MIT).
- Why vendored: upstream is GitLab-hosted and not publicly reachable; 0.8.3 is
  the last release and has no RTSP audio egress.
- The crate version stays `0.8.3` so the workspace `=0.8.3` requirement resolves
  through `[patch.crates-io]`.

## Local changes

All changes are in `src/protocol/rtp.rs`, `src/protocol/rtsp/egress.rs`,
`src/protocol/rtsp/sdp.rs`, `src/packager/`, `src/protocol/rtmp/mod.rs`,
`src/protocol/mod.rs`, `src/codec/av1.rs`, and `Cargo.toml`.

1. `src/protocol/rtp.rs`: new `AacPacketizer` (RFC 3640 AAC-hbr egress) plus a
   `MAX_AAC_AU_SIZE` constant. It carries a raw AAC access unit in a 16-bit
   `AU-headers-length` of 16, a 16-bit AU-header (`sizelength=13` size,
   `indexlength=3` index 0), then AU bytes. The marker bit is set on the packet
   completing the AU, the sequence number advances per packet, packet buffers
   are recycled like `RtpPacketizer::packetize_into`, and AUs are fragmented
   across packets to the MTU (item 10); AUs larger than 8191 bytes are skipped
   (the 13-bit size field cannot represent them). Includes unit tests for header
   bytes, sequence, marker, timestamp, round-trip through `AacDepacketizer`, and
   oversized-AU handling.

2. `src/protocol/rtsp/egress.rs`: RTSP **audio egress** (H.264/H.265 + AAC).

   - `build_sdp(codec, audio)` adds an optional AAC track when the stream has a
     cached `CodecId::AAC` config:
     `m=audio 0 RTP/AVP 97`, `a=rtpmap:97 MPEG4-GENERIC/<rate>/<channels>`,
     `a=fmtp:97 streamtype=5;profile-level-id=1;mode=AAC-hbr;sizelength=13;indexlength=3;indexdeltalength=3;config=<hex ASC>`,
     `a=control:streamid=1`. Video stays `streamid=0`. Sample rate and channel
     count are decoded from the AudioSpecificConfig (4-bit frequency index and
     channel config; defaults 48000/2).
   - DESCRIBE passes `handle.cached_configs().1` into `build_sdp`.
   - SETUP distinguishes tracks from the URI's `streamid=` / `trackID=` (0 or
     absent = video, 1 = audio), and returns 404 for an audio SETUP when no AAC
     config was advertised. It stores per-track transport state: TCP
     interleaved channels (video default 0, audio default 2, echoing the
     client's `interleaved=a-b` pair) or separate UDP `UdpMedia` sockets per
     track. A session may not mix transports; a mixed SETUP returns 461 rather
     than silently sending a track nowhere.
   - PLAY over TCP-interleaved sends video on the video channel and AAC on the
     audio channel: ADTS headers are stripped (7 bytes, or 9 with CRC, detected
     via the `0xFFF` syncword; already-raw frames pass through), CONFIG frames
     are skipped, PT is 97, the audio SSRC is distinct, and the RTP timestamp is
     `pts_ms * sample_rate / 1000`.
   - PLAY over UDP sends both tracks to their per-track client RTP ports.
     H.264/H.265 behavior is unchanged.
   - DESCRIBE, SETUP, and PLAY are all gated through one shared
     `player_allowed` check: the egress-gate token is drawn from the request's
     `Authorization: Basic` header first (`basic_auth_token`: the password is
     the token, or the user when the password is empty, or a bare value with no
     `:`), falling back to the existing `?token=` query parameter. A rejected
     DESCRIBE returns 401 with the `WWW-Authenticate: Basic
     realm="screen-spy"` challenge and an empty body (no SDP), so an
     unauthenticated client no longer learns tracks/codecs/layout; PLAY stays
     gated as defense in depth. Publisher SETUP (after ANNOUNCE) is ingress and
     is not gated here — RECORD authorizes it. This lets players that send
     Basic auth (ffmpeg, Home Assistant Generic Camera) authenticate without
     putting the token in the URL. The query-token path is unchanged.
   - Unit tests cover SDP audio advertisement, track-id parsing, ADTS stripping,
     deriving the AAC track from a cached config, Basic-auth/query-token
     extraction, and gated DESCRIBE/SETUP (401 without/wrong token with an empty
     body, 200 with both tracks, and publisher SETUP not gated).

3. `src/codec/av1.rs`: behavior-neutral refactor of `parse_sequence_header`'s
   `level` binding to a single `let level = if ... { ... } else { ... }`
   expression. The vendored crate is a workspace member (so
   `cargo test -p arcly-stream` works), which puts it under the workspace's
   `clippy -D warnings`; upstream's late initialization tripped
   `clippy::needless_late_init`. No parsing behavior changes.

4. `Cargo.toml`: adds the `base64 = "0.22"` dependency (already pinned by the
   workspace) so `egress.rs` can decode the `Authorization: Basic` header. No
   other dependencies change.

5. `src/protocol/rtmp/mod.rs`: optional **RTMPS ingest**. `RtmpHandler` gains a
   `with_tls(Arc<rustls::ServerConfig>)` builder; when set, each accepted TCP
   stream is wrapped in a `tokio_rustls::server::TlsStream` before the normal
   RTMP handshake and session state machine run over it. A TLS port never falls
   back to plaintext: the TLS handshake is always attempted first, so a
   plaintext RTMP client (C0/C1 bytes) is refused by the handshake.
   `handle_connection` is now generic over `AsyncRead + AsyncWrite + Unpin` and
   splits with `tokio::io::split` so both `TcpStream` and `TlsStream<TcpStream>`
   drive the same session code.

6. `src/protocol/rtsp/egress.rs`: optional **RTSPS egress**. `RtspServer` gains
   a `with_tls(Arc<rustls::ServerConfig>)` builder; when set, accepted TCP
   streams are wrapped in `TlsStream` before the `OPTIONS → DESCRIBE → SETUP →
   PLAY` state machine (and the ANNOUNCE/RECORD ingest path) run over them.
   Plaintext RTSP on the TLS port is refused by the TLS handshake. The whole
   egress/ingest stack (`serve_connection`, `read_request`, `record`,
   `record_udp`, `play`, `play_udp`, `RtspSink`, `send_frame`) is now generic
   over `AsyncRead + AsyncWrite + Unpin + Send`; the peer `SocketAddr` is passed
   in from the accept loop instead of read back from `TcpStream::peer_addr`,
   which `TlsStream` does not expose.

7. `Cargo.toml`: adds `rustls = "0.23"` (ring provider, TLS 1.2/1.3, no default
   features) and `tokio-rustls = "0.26"` for the TLS listeners, plus `rcgen`
   as a dev-dependency so the fork's own unit tests can mint a self-signed
   certificate and exercise a real TLS handshake.

8. `tests/all.rs` + `Cargo.toml`: upstream's three integration targets
   (`integration`, `parser_panic_sweep`, `smoke`) are folded into one
   `[[test]]` executable, each suite a module in `tests/all.rs`. They only use
   absolute `arcly_stream::` imports, so module scope changes nothing. Three
   targets linked the all-features library three times, which was the peak
   memory of the workspace test build. `[lib] doctest = false` likewise drops
   ~30 doc-example compile+link steps; the workspace's own crates already set
   it.

9. `src/protocol/rtsp/{sdp,egress}.rs`: **RTSP ingest audio (AAC)**.
   `a=fmtp config=<hex>` is hex-decoded into `MediaDescription::aac_config`
   (`Sdp::audio_config()`, `Sdp::audio_clock_rate()`). A publisher's audio
   `SETUP` is accepted when its ANNOUNCE SDP announced AAC; the playback-registry
   check still gates a player (404 without a cached AAC config). At RECORD the
   SDP AudioSpecificConfig is published as an AAC CONFIG frame before any AU, so
   the MPEG-TS/HLS packager can ADTS-wrap raw AUs. TCP-interleaved audio is
   demuxed on the negotiated channel, UDP audio gets its own RTP socket, and
   `RtpClock` converts the SDP clock rate to monotonic milliseconds (32-bit
   unwrap; out-of-order packets clamp). An audio SETUP that reuses the video
   interleaved channel is refused with 461 instead of silently shadowing video.

10. `src/protocol/rtp.rs`: **AAC RTP fragmentation and reassembly**.
    `AacPacketizer::try_packetize_into` fragments an AU to the negotiated MTU as
    RFC 3640 §3.2.3.1: every packet repeats the whole-AU size in its AU-header,
    shares the timestamp, takes consecutive sequence numbers, and only the last
    sets the marker. An AU over 8191 bytes cannot be fragmented (the AU-header
    names the whole AU) and returns `PacketizeError::AuTooLarge`;
    `packetize_into` remains a wrapper that drops it. `AacDepacketizer::push_packet`
    is the stateful inverse: it reassembles fragments and drops the partial AU
    on a size/timestamp/sequence mismatch or loss.

11. `src/packager/{mod,engine,playlist}.rs`: **HLS start sequence**.
    `HlsSegmenter::with_start_seq` / `SegmentEngine::with_start_seq` number
    segments from a seed; `HlsPlaylist::with_start_seq` seeds
    `#EXT-X-MEDIA-SEQUENCE`, and `push` never moves it backwards. `new()` routes
    through `SegmentEngine::new` / `HlsPlaylist::new`, which delegate with 0, so
    upstream behavior is unchanged. The media supervisor
    scans `live/<agent>/` for `segN.ts` at each spawn and seeds past the highest
    (capped at 1e9) so segment URIs and the media sequence survive a publisher
    reconnect or process restart.
