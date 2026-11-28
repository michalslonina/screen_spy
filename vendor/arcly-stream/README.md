<div align="center">

# 🎬 arcly-stream

### A high-performance, open-extensible live-media streaming **kernel** for Rust

Lock-free zero-copy fan-out · instant-start GOP replay · a pluggable
multi-protocol ingestion layer · a feature-gated pure-Rust media plane —
with **zero** baked-in config, metrics singleton, or HTTP runtime.

[![crates.io](https://img.shields.io/crates/v/arcly-stream.svg)](https://crates.io/crates/arcly-stream)
[![docs.rs](https://img.shields.io/docsrs/arcly-stream)](https://docs.rs/arcly-stream)
[![license](https://img.shields.io/crates/l/arcly-stream.svg)](#-license)
[![MSRV](https://img.shields.io/badge/MSRV-1.85-blue.svg)](#-minimum-supported-rust-version)
[![unsafe forbidden](https://img.shields.io/badge/unsafe-forbidden-success.svg)](#-guarantees)

</div>

---

## 👀 At a Glance

Every streaming server re-solves the same hard core: fan one publisher's frames
out to thousands of late-joining subscribers — **without copying payloads,
without locks on the hot path, and without silently dropping the slow ones.**
Everything else — which wire protocol you ingest, how you package egress, where
you store, how you authorize and observe — is deployment-specific.

`arcly-stream` is exactly that core, extracted and hardened into an **embeddable
kernel**. You implement a few small traits for the parts unique to your system;
the kernel owns the lock-free pub/sub bus, instant-start replay, back-pressure,
lifecycle, and QoS. It ships **no opinion** about your runtime: no global
registry, no TOML schema, no HTTP server.

```rust
use arcly_stream::prelude::*;

let engine = Engine::builder()
    .max_publishers(10_000)
    .application(AppSpec::new("live").gop_cache(120)) // instant-start replay
    .build();
assert_eq!(engine.list_apps().len(), 1);
```

## 🔄 Coming from a standalone server (xiu, MediaMTX, Ant Media)?

Those are **daemons**: you run a binary, point a TOML/YAML file at it, and extend
it by forking. `arcly-stream` is the opposite shape — a **library** you embed in
*your* Rust service, so your application owns the process, the runtime, and the
control plane. The mapping is direct:

| Standalone server | arcly-stream embedding |
|---|---|
| Edit `config.toml`, restart | Call `EngineBuilder` methods at startup — config is your code |
| Built-in HTTP API | Wire the engine into *your* Axum/Hyper handlers; the kernel imposes no framework |
| Fork to add auth / storage / metrics | Implement `StreamAuthenticator` / `StorageBackend` / `Observer` traits |
| Add a protocol = patch the server | Implement `InboundProtocol`, register with `.protocol(...)` |
| One global process | Instantiate as many `Engine`s as you like — it's `Send + Sync`, no singletons |

If you want a turnkey server, run a daemon. If you're **building a product** that
happens to stream — and want the lock-free core without inheriting someone's
framework — embed this.

## 📦 Capability Matrix

| Capability | Status | Reach it via |
|---|---|---|
| Zero-copy broadcast fan-out | ✅ **Core** | `StreamHandle::subscribe_resilient` |
| Instant-start GOP replay | ✅ **Core** | `AppSpec::gop_cache(n)` + `gop_cache_bytes(n)` (memory-bounded) + `replay_buffer()` |
| Publish/play authorization | ✅ **Core** | `StreamAuthenticator` (permit-all default) |
| Live QoS (bitrate / fps) | ✅ **Core** | `StreamHandle::qos()` |
| Timebase rescaling | ✅ **Core** | `MediaFrame::{pts_in,dts_in,duration_in}(timescale)` — ms → 90 kHz / sample rate / CMAF |
| Slow-subscriber eviction | ✅ **Core** | `Subscription::max_lag`, or `AppSpec::subscriber_max_lag` (per-app default) |
| Idle-stream reaper | ✅ **Core** | `EngineBuilder::idle_timeout` |
| Coordinated graceful shutdown | ✅ **Core** | `Engine::serve_until_signal` — SIGINT/SIGTERM (Unix) + CTRL_CLOSE/SHUTDOWN/BREAK (Windows) |
| **Pluggable protocol ingestion** | ✅ **Core** | **`InboundProtocol` trait** |
| **RTMP publish / play** | ✅ `rtmp` | `protocol::rtmp::RtmpHandler` |
| **RTSP ingest (IP cameras)** | ✅ `rtsp` | `protocol::rtsp::RtspHandler` — client-pull, `OPTIONS`→`PLAY`, SDP, TCP-interleaved RTP (H.264 + H.265), **Digest/Basic auth** |
| **RTSP server (egress + ingest)** | ✅ `rtsp` | `protocol::rtsp::RtspServer` — **bidirectional**: serve players (`DESCRIBE`→`SETUP`→`PLAY`) and **ingest publishers** (`ANNOUNCE`→`RECORD`) over **UDP (RTP/AVP) or TCP-interleaved** transport, H.264 + H.265, with **egress gating** (`with_gate` → `401`) |
| **ONVIF camera discovery** | ✅ `onvif` | `OnvifDiscovery::probe()` — WS-Discovery multicast for `NetworkVideoTransmitter` cameras; device URLs/scopes, **no XML/SOAP dependency** |
| **SRT server (ingest + egress)** | ✅ `srt` | `protocol::srt::SrtHandler` — **multi-connection** listener; `streamid` routes each caller by mode (libsrt-compatible): `m=publish` **ingests** (MPEG-TS demux, CRC-verified PAT/PMT, **full ARQ** NAK/ACK recovery), `m=request` **serves** a stream back as MPEG-TS with ARQ retransmission (`with_playback` + egress gate) |
| **SRT AES encryption** | ✅ `srt-encrypt` | `SrtHandler::with_passphrase` / `SrtCaller::with_passphrase` — AES-CTR + KMREQ/KMRSP (AES-128/192/256), **no crypto dependency** |
| **WebRTC WHIP ingest / WHEP egress** | ✅ `webrtc` | `protocol::webrtc::{WhipEndpoint, WhepEndpoint}` — SDP signaling + RTP/RTCP routing, **simulcast** ingest, **trickle ICE** (`parse_trickle`), **data-channel** negotiation; egress packetizes H.264/H.265, over a pluggable `DtlsSrtpTransport`, with an optional **egress gate** (`WhepEndpoint::with_gate`) |
| **WebRTC SFU plane** | ✅ `webrtc` | RTCP feedback parse/build (`rtcp::parse_compound`/`build_sr`), **viewer-driven keyframe recovery** (`StreamHandle::request_keyframe`), **per-viewer adaptive bitrate** (`select_layer` + transcoded rungs via `transcode::drive_abr_ladder`), **conference rooms** (`webrtc::Room`) + **active-speaker** (`DominantSpeaker`), and `DtlsSrtpTransport::peer_stats` |
| **RTP payload formats** | ✅ `rtsp`/`webrtc` | `protocol::rtp` — H.264 (RFC 6184), H.265 (RFC 7798), VP9 (draft-ietf-payload-vp9), AV1 (AOMedia) packetizers + depacketizers |
| **MPEG-TS muxing (playable)** | ✅ `mpegts` | `packager::MpegTsMuxer` — H.264 + H.265 (`+codec-h265`) video, AAC audio |
| **Fragmented-MP4 / CMAF muxing** | ✅ `fmp4` | `packager::Fmp4Muxer` — H.264 `avc1` + H.265 `hvc1` (`+codec-h265`) + AV1 `av01` (`+codec-av1`) + VVC `vvc1` (`+codec-vvc`) init, codec-generic fragments (LL-HLS) |
| **Production token auth** | ✅ `auth-token` | `auth::TokenAuthenticator` — HMAC-SHA-256, dependency-free |
| **Audit trail / structured telemetry** | ✅ **Core** | `FileAuditSink`, `StandardTelemetry` |
| H.264/265 · AV1 · VP9 · VVC · AAC parsing | 🧩 `codec*` | `codec::{h264,h265,av1,vp9,vvc,aac}` |
| HLS / LL-HLS packaging | 🧩 `hls` | `HlsSegmenter` + `HlsPlaylist` |
| Recording (VOD / DVR) | 🧩 `record` / companion | `RecordingSink` (segmented), or `arcly-stream-transcode::FileRecorder` — **copy-only** remux of any live stream to a single `.mp4`/`.ts`/`.flv` |
| Filesystem storage | 🧩 `storage-fs` | `FsStorage` |
| Prometheus metrics | 🧩 `metrics` | `PrometheusObserver` |
| Hardware transcode / ABR | 🧩 companion | `arcly-stream-transcode` — per-stage CPU/GPU plan; `ffmpeg` feature = real video decode/scale/encode + single-device GPU zero-copy (CUDA/QSV/VAAPI) + **audio re-encode (AAC/Opus)** + **JPEG thumbnails / shared-decode preview frame-tap** + **multi-GPU least-loaded scheduler** (NVENC session accounting, CPU graceful-degrade) + **file recording** (`FileRecorder`, copy to MP4/TS/FLV) |
| Edge federation | ✅ `cluster` / companion | in-process `InProcessRelay` (feature `cluster`), or **cross-machine** `arcly-stream-cluster` (TCP relay + **HA leased directory** + reconnect/failover + shared-secret auth + **opt-in mutual TLS**) |

> ✅ **Core/feature** = shipped, native-Rust, `unsafe`-free.
> 🧭 **Seam** = a documented public trait you implement in your own crate; the
> kernel never drags in a native transport or codec you didn't ask for.
>
> **WebRTC scope note:** the `webrtc` feature ships the WHIP/WHEP **signaling**
> (SDP offer/answer), **RTP/RTCP routing**, RTCP feedback (PLI/FIR/NACK/RR/REMB
> parse + PLI/FIR/SR build), **viewer-driven keyframe recovery**, **per-viewer
> adaptive bitrate** (simulcast layer selection + transcoded rungs),
> **conference rooms + active-speaker**, **simulcast** negotiation/demux,
> **trickle-ICE** candidate parsing, and **data-channel** SDP negotiation
> natively. The DTLS/SRTP/ICE/SCTP crypto transport — plus the mechanisms it
> owns (NACK/RTX retransmission, BWE, BUNDLE) — is **injected** by the host
> through the `DtlsSrtpTransport` trait, satisfied by the `arcly-stream-webrtc`
> companion (str0m) — so the kernel stays crypto-free and
> `#![forbid(unsafe_code)]`. See `docs/webrtc-fullness-plan.md`. SRT ships with full ARQ loss recovery, and AES-CTR
> encryption (KMREQ/KMRSP) is available behind the opt-in `srt-encrypt` feature
> with **no crypto dependency**.

## 🏛 Architecture

Three tiers — an always-on **Open Kernel**, an **Injected Multi-Protocol Layer**,
and a **Feature-Gated Media Plane**:

```text
                       ┌─────────────────────────────────────────────────┐
                       │                  OPEN KERNEL                     │
                       │                 (always compiled)                │
   publisher ────────▶ │  Engine · StreamHandle                          │ ─────▶ subscribers
 (any protocol)        │   • broadcast fan-out (zero-copy Arc<Frame>)    │   (packager / SFU /
                       │   • GOP cache → instant-start replay            │    recorder / edge)
                       │   • live QoS (bitrate / fps)                    │
                       │  PublishRegistry · PlaybackRegistry · EventBus  │
                       │  Observer · StreamAuthenticator · AuditSink     │
                       └─────────────────────────────────────────────────┘
                          ▲ implements                       ▲ feature-gated, pure Rust
        ┌─────────────────┴───────────────────┐  ┌───────────┴──────────────────────────┐
        │   INJECTED MULTI-PROTOCOL LAYER      │  │           MEDIA PLANE                 │
        │        (trait: InboundProtocol)      │  │          (opt-in features)            │
        │  RtmpHandler   reference impl  ✅    │  │  MpegTsMuxer   playable .ts     ✅    │
        │  IngestContext · PublishSession      │  │  codec  H.264/265 · AV1/VP9/VVC · AAC │
        │  ── your crate ──────────────────    │  │  hls    Packager + segmenter          │
        │  MyRtspHandler · MyWhipHandler …     │  │  record RecordingSink (VOD/DVR)       │
        └──────────────────────────────────────┘  └───────────────────────────────────────┘
```

A new wire protocol is **one `InboundProtocol` impl in your own crate**,
registered on the builder — no kernel fork. `RtmpHandler` is just the first
reference implementation of that public trait.

### Workspace layout

```text
arcly-stream/             the published library crate (this README documents it)
arcly-stream-macros/      optional proc-macros (the `macros` feature)
arcly-stream-cluster/     cross-machine ClusterRelay over TCP (directory + failover)
arcly-stream-transcode/   real FFmpeg transcoding + single-device GPU zero-copy
examples/
  minimal_ingest/         MediaSource + Observer, drive the bus
  custom_protocol/        legacy ProtocolHandler + Engine::serve
  custom_protocol_plugin/ custom InboundProtocol registered alongside RTMP
  enterprise_gateway/     RTMP + token auth + FS recording + metrics + audit
  multi_protocol_gateway/ RTMP + RTSP pull + SRT + WHIP under one engine
  codec_inspect/          per-codec random-access + HLS codec strings
  rtmp_to_hls/            real RTMP ingest → MPEG-TS HLS on disk
```

### Design invariants

- **Zero-copy** — one publish clones an `Arc<MediaFrame>` pointer per subscriber,
  never the payload (`bytes::Bytes`).
- **Lock-free hot path** — `tokio::broadcast` fan-out; `ArcSwap` + atomics for
  cached config, GOP head, and QoS.
- **No global state** — telemetry, auth, and audit are *injected* traits with
  safe defaults; instantiate as many engines per process as you like.
- **Contracts are traits** — protocols depend on `PublishRegistry`, not the
  concrete `Engine`, so a host can swap the bus.
- **`#![forbid(unsafe_code)]`** + **`#![deny(missing_docs)]`** — no `unsafe`, and
  every public item documented; both compiler-enforced.

## 🚀 Quick Start

### A real RTMP-in → HLS-out origin

The `rtmp` handler ingests from OBS or FFmpeg; the `mpegts` muxer writes playable
HLS. Run the bundled, fully-wired version:

```bash
cargo run -p rtmp-to-hls
# ffmpeg -re -i input.mp4 -c:v libx264 -c:a aac -f flv rtmp://localhost:1935/live/cam
# → playable HLS under ./hls/live/cam/index.m3u8
```

The origin itself is a few lines — register the handler on the builder and serve:

```rust,ignore
use arcly_stream::prelude::*;
use arcly_stream::protocol::rtmp::RtmpHandler;

#[tokio::main]
async fn main() -> arcly_stream::Result<()> {
    let engine = Engine::builder()
        .application(AppSpec::new("live").gop_cache(120)) // instant-start
        .protocol(RtmpHandler::new("0.0.0.0:1935".parse().unwrap()))
        .build();

    // Publish to rtmp://host/live/<stream>; point an HlsSegmenter + MpegTsMuxer
    // at the same stream for HLS egress.
    engine.serve_registered_until_signal().await
}
```

### Plug in a custom third-party protocol

Teach the engine a brand-new wire protocol from *your own crate* — implement the
public `InboundProtocol` trait and register it on the builder **alongside** the
native RTMP handler. Both run concurrently under one coordinated shutdown.

```rust,ignore
use arcly_stream::prelude::*;
use arcly_stream::inbound::{InboundProtocol, IngestContext};
use arcly_stream::protocol::rtmp::RtmpHandler;

struct MyProtocol { /* listener config, handshake state … */ }

#[async_trait]
impl InboundProtocol for MyProtocol {
    fn name(&self) -> &'static str { "my-proto" }

    async fn serve(&self, ctx: IngestContext, shutdown: CancellationToken)
        -> arcly_stream::Result<()>
    {
        // 1. bind your listener · 2. accept + handshake · 3. resolve a StreamKey
        let session = ctx.open_publish(StreamKey::new("live", "cam")).await?;
        // 4. bridge decoded access units → MediaFrame and publish:
        //    session.publish_frame(frame)?;   // → fan-out · GOP cache · QoS
        shutdown.cancelled().await;            // 5. wind down on shutdown
        session.finish().await                 //    (Drop releases it otherwise)
    }
}

let engine = Engine::builder()
    .application(AppSpec::new("live").gop_cache(120))
    .protocol(RtmpHandler::new("0.0.0.0:1935".parse().unwrap())) // native
    .protocol(MyProtocol { /* … */ })                            // yours
    .build();
```

A full runnable version lives in
[`examples/custom_protocol_plugin`](examples/custom_protocol_plugin).

**Runtime contract:** workers are `Send + Sync + 'static`, must observe
`shutdown` and return promptly, and run on a Tokio runtime. Returning `Err`
trips the engine's coordinated teardown, winding sibling workers down too.
Existing `ProtocolHandler` impls keep working — a blanket bridge makes every one
an `InboundProtocol` automatically.

## 🧩 Extension points (the traits you implement)

| Trait | Purpose |
|-------|---------|
| `InboundProtocol` | **Teach the engine a new wire protocol** (RTMP, RTSP, SRT, WHIP all shipped — and your own is one impl away) |
| `DtlsSrtpTransport` | Plug a WebRTC crypto backend (DTLS/SRTP/ICE) behind the native WHIP/WHEP signaling |
| `MediaSource` / `MediaSink` | Produce / consume frames (driven by `Engine::pump_source`) |
| `StorageBackend` | Object storage for segments & recordings |
| `Muxer` | Container byte-format for HLS segments (MPEG-TS shipped; fMP4/CMAF DIY) |
| `Transcoder` | Decode/scale/encode into an ABR ladder |
| `StreamAuthenticator` | Authorize publish / play (permit-all by default) |
| `Observer` / `AuditSink` / `HealthCheck` | Telemetry, audit trail, readiness |
| `ClusterRelay` | Origin/edge discovery & stream federation |
| `PublishRegistry` / `PlaybackRegistry` / `EventBus` | Swap the engine for your own bus |

## ⚙️ Cargo features

| Feature | Effect |
|---|---|
| *(none)* | Pure kernel: frame model, bus, auth/audit/health/cluster contracts |
| `codec` | H.264 NAL/SPS + AAC ADTS parsers |
| `codec-h265` / `-av1` / `-vp9` / `-vvc` / `codecs-all` | Next-gen codec parsers |
| `ingest` | Shared TCP accept loop, keyframe gate, rate limiter, NAL scan |
| `rtmp` | Working RTMP publish/play (`RtmpHandler`) |
| `rtsp` | Native RTSP client-pull ingest (`RtspHandler`) + serving (`RtspServer`) — IP cameras over TCP-interleaved RTP |
| `onvif` | ONVIF WS-Discovery camera probe (`OnvifDiscovery`) — dependency-free SOAP/XML |
| `srt` | Native SRT listener ingest (`SrtHandler`) — handshake + MPEG-TS demux + full ARQ loss recovery |
| `srt-encrypt` | SRT AES-CTR encryption + KMREQ/KMRSP key exchange (`with_passphrase`) — no crypto dependency |
| `udp` | Plain MPEG-TS-over-UDP ingest (`UdpTsHandler`) — `udp://` / multicast contribution feed |
| `webrtc` | WHIP ingest + WHEP egress signaling, RTP/RTCP routing & packetization, simulcast/trickle-ICE/data-channel (`WhipEndpoint`/`WhepEndpoint`) over a pluggable `DtlsSrtpTransport` |
| `mpegts` | Native MPEG-TS muxer (`MpegTsMuxer`) — playable `.ts` (H.264/H.265 + AAC) |
| `fmp4` | Native fragmented-MP4/CMAF muxer (`Fmp4Muxer`) — LL-HLS init + fragments (H.264/H.265/AV1/VVC) |
| `hls` | HLS/LL-HLS packager + segmenter + playlists |
| `record` | Segment/recording sink over a `StorageBackend` |
| `storage-fs` | Filesystem `StorageBackend` |
| `metrics` | Prometheus `Observer` |
| `auth-token` | Production HMAC-signed token `StreamAuthenticator` (dependency-free) |
| `cluster` | In-process `ClusterRelay` reference (`InProcessRelay` + `ClusterDirectory`) |
| `macros` | `#[derive(MediaSink)]`, `#[protocol]` |
| `full` | Everything |

## 🧰 Examples

```bash
cargo run -p minimal-ingest          # synthetic publisher + resilient subscriber
cargo run -p custom-protocol         # ProtocolHandler driven by Engine::serve
cargo run -p custom-protocol-plugin  # custom InboundProtocol registered with RTMP
cargo run -p enterprise-gateway      # RTMP + token auth + FS recording + metrics + audit
cargo run -p multi-protocol-gateway  # RTMP + RTSP pull + SRT + WHIP under one engine
cargo run -p codec-inspect           # codec::dispatch over H.264/265/AV1/VP9/VVC
cargo run -p rtmp-to-hls             # real RTMP origin → playable HLS
cargo bench  -p arcly-stream         # broadcast fan-out throughput (criterion)
```

## 🛡 Guarantees

- **`#![forbid(unsafe_code)]`** — no `unsafe` in the kernel, compiler-enforced.
- **`#![deny(missing_docs)]`** — every public item is documented.
- **Zero-copy** payloads (`bytes::Bytes`), **lock-free** fan-out.
- **No singletons** — many engines per process; ideal for tests.

## 📐 Minimum Supported Rust Version

`arcly-stream` supports **Rust 1.85** and later. An MSRV bump is a minor-version
change.

## 📚 Documentation

Full API docs are on [docs.rs/arcly-stream](https://docs.rs/arcly-stream). See
[`BLUEPRINT.md`](BLUEPRINT.md) for the extraction analysis and the mapping from
the original 25-crate `stream-center` to this single crate.

## 📄 License

MIT.
