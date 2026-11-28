# arcly-stream 0.8.3 media gate — report

**Verdict: ADOPT WITH WORKAROUNDS.**

The core live path is proven end-to-end: RTMP H.264/AAC ingest -> HLS with one
H.264 and one AAC track; RTSP egress serves H.264; RTSP ANNOUNCE/RECORD ingests
H.264. The workarounds are RTSP egress audio (not implemented upstream), RTSP
ingest AAC (silently dropped), HLS sequence restart on publisher reconnect, and
the ONVIF server facade (not in arcly). The 0.8.3 supply-chain risk is real but
bounded by pinning and vendoring.

- Crate source read: `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/arcly-stream-0.8.3/`
- Prototype: `/home/af1n/repo/screen_spy/prototype/arcly-media`
- Binary: `arcly-prototype` (own `[workspace]`, `arcly-stream = "=0.8.3"`)
- Gate: `scripts/prototype.sh` — self-testing, exits 0 on PASS
- Full run log: `~/.cache/larg-logs/2026-11-28.log`

## Gate result

| Item | Result | Detail |
|---|---|---|
| control-positive | PASS | ffmpeg sample ffprobes as `h264` + `aac` |
| control-negative | PASS | ffprobe exits 1 on nonexistent file |
| listeners | PASS | RTMP `127.0.0.1:1935`, RTSP `127.0.0.1:8554` |
| rtmp-to-hls | PASS | `live/cam/index.m3u8` + 2 `.ts` in <15 s |
| hls-start-latency | INFO | 2-segment (4 s) playable window 4,166 ms after push start |
| hls-video | PASS | exactly one `video/h264` |
| hls-audio | PASS | exactly one `audio/aac` |
| hls-duration | PASS | 8.031 s (sum of ffprobed `.ts` durations) |
| rtsp-egress-video | PASS | `video/h264` over TCP-interleaved |
| rtsp-egress-audio | ABSENT (reported) | arcly RTSP egress is video-only |
| rtsp-announce | PASS | H.264+AAC ANNOUNCE produced `live/cam2` HLS |
| rtsp-announce-audio | ABSENT (reported) | RECORD depacketizes channel 0 video only |
| resources | INFO | RSS 8,580 kB, CPU 0.5% (2 s avg, two publishers) |
| sigterm | PASS | exit 0 in 13 ms |
| no-orphans | PASS | no ffmpeg process left |

Run 1 of the same gate measured RSS 10,328 kB / CPU 1.5%; run 2 measured
8,580 kB / 0.5%. Range: **~8.6–10.3 MB RSS, 0.5–1.5% CPU** for two concurrent
synthetic publishers (640x360@30 + 320x180@15) on this machine.

## Exact commands and output

RTMP push (H.264/AAC -> HLS; also the RTSP egress source):

```bash
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 15 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f flv rtmp://127.0.0.1:1935/live/cam
```

RTSP egress probe:

```bash
ffprobe -v error -rtsp_transport tcp \
  -i rtsp://127.0.0.1:8554/live/cam \
  -show_entries stream=codec_type,codec_name -of json
```

```json
{"streams":[{"codec_name":"h264","codec_type":"video"}]}
```

RTSP ANNOUNCE push (H.264 + AAC first; AAC is accepted at the RTSP layer but
never depacketized):

```bash
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=320x180:rate=15" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" \
  -t 8 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 30 -pix_fmt yuv420p \
  -c:a aac -b:a 96k -ar 48000 -ac 2 \
  -f rtsp -rtsp_transport tcp rtsp://127.0.0.1:8554/live/cam2
```

```text
2026-11-28T13:41:13.737Z INFO ... rtsp ingest (RECORD/TCP) started stream=live/cam2 codec=H264
2026-11-28T13:41:13.802Z INFO arcly_prototype: hls packager started stream=cam2
```

Local HLS probe (`cam`):

```bash
ffprobe -v error -allowed_extensions ALL \
  -i "$HLS/live/cam/index.m3u8" \
  -show_entries stream=codec_type,codec_name -of json
```

```json
{"streams":[
  {"codec_name":"h264","codec_type":"video"},
  {"codec_name":"aac","codec_type":"audio"}
]}
```

Local HLS probe (`cam2`, RTSP ingest):

```json
{"streams":[{"codec_name":"h264","codec_type":"video"}]}
```

Per-segment durations used for the >=3 s assertion (playlist format duration is
`N/A` on live HLS):

```text
seg0.ts 2.005333
seg1.ts 2.010333
seg2.ts 2.016333
seg3.ts 2.000333
```

Playlist tail after shutdown:

```text
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXTINF:2.000,
seg0.ts
...
#EXT-X-ENDLIST
```

Signals: `SIGTERM` produced `Protocol handler stopped protocol="rtmp"`,
`hls packager finished stream=cam`, `hls packager finished stream=cam2`,
`clean shutdown`; exit status 0.

## Protocol results

**HLS audio: WORKS.** RTMP AAC sequence header + raw AUs arrive as ADTS from
arcly's RTMP handler; `MpegTsMuxer` passes ADTS through and declares the audio ES
in the PMT. `ffprobe` sees exactly one AAC stream.

**RTSP egress audio: ABSENT.** `RtspServer` builds an SDP with one `m=video`
track; `send_frame` skips any non-video frame. This matches the crate docs. Any
consumer requiring audio must use HLS or RTMP.

**RTSP ANNOUNCE ingest: WORKS for H.264; AAC is silently dropped.** The server
accepts the AAC-bearing ANNOUNCE/SETUP/RECORD, logs `codec=H264`, and ingests
channel 0 only (`drain_record` ignores `channel != 0`). The HLS output for
`cam2` is video-only. No error is returned to the publisher, so a client can
believe audio was accepted. Video-only retry was unnecessary because the
AAC attempt itself produced valid video HLS.

## API friction and missing pieces

1. `arcly_stream::prelude::*` re-exports `arcly_stream::Result<T>`, which
   shadows `std::result::Result<T, E>`. Any downstream CLI with
   `Result<T, Box<dyn Error>>` must write `std::result::Result` explicitly.
2. `RtspServer` is not an `InboundProtocol`, so it cannot be registered with
   `EngineBuilder::protocol`; it must be spawned separately and given the same
   `CancellationToken` as `serve_registered`. Coordinated teardown then works
   only because the host shares one token.
3. There is no packager supervisor. `HlsSegmenter` is per-stream and
   `StreamHandle::package_to` blocks until stream end; the host must discover
   live streams (`Engine::list_streams`, or `EventBus::subscribe_events`), spawn
   one packager per stream, detect task exit, and respawn after reconnect. The
   prototype's pure `Supervisor` (7 unit tests) implements that state machine.
4. HLS sequence numbering restarts at `seg0.ts` on every publisher reconnect and
   overwrites the previous `index.m3u8`. There is no session/continuity concept.
   Production must accept overwrite, namespace by session, or manage sequence
   numbers outside arcly.
5. Live HLS playlists have no duration tag; `ffprobe -show_entries
   format=duration` returns `N/A`. Use segment durations or `#EXTINF`.
6. Play-token enforcement is not wired by the engine's authenticator alone:
   `RtmpHandler`/`RtspServer` playback paths use `EgressGate`, while
   `TokenAuthenticator` gates publish (and play only if `gate_playback(true)`,
   which the RTSP server does not consult). Wire `with_gate(EgressGate)` for
   play tokens.
7. Readiness probes that open and close a TCP connection to RTMP produce
   `WARN rtmp session ended with error ... early eof`. Harmless but noisy.
8. `onvif` is discovery-only (`OnvifDiscovery::probe`, WS-Discovery); there is
   no ONVIF device/server facade (GetProfiles/GetStreamUri).
9. UDP RTSP transport exists for playback and ingest but was not exercised; the
   gate used TCP-interleaved only.
10. No built-in HTTP server, by design; HLS must be served from disk by axum.

## Risks

- **Release age / churn.** crates.io metadata (verified 2026-11-28): 21 versions,
  0.1.0 on 2026-06-13T20:19Z, 0.8.3 on 2026-06-27T06:53Z; **no release since**
  (~5 months). Total downloads 769; 0.8.3 itself has 100. This is a young,
  fast-iterated crate, not a battle-tested one.
- **Repository access.** `https://gitlab.com/arcly/arcly-stream` returns
  HTTP 302 to `users/sign_in` from this environment (anonymous repo access
  effectively 403). Issues, CI, commit history, and future direction cannot be
  inspected.
- **Mitigation.** Pin `=0.8.3`, vendor the source, keep the source review in
  this report, and retain an ffmpeg-based fallback path for packaging if the
  crate stalls.

## Integration mapping

- **Server embeds the engine.** Build one `Arc<Engine>` with
  `AppSpec::new("live").gop_cache(120).broadcast_capacity(4096)`, register
  `RtmpHandler` on the builder, and run `serve_registered(token)`. Spawn
  `RtspServer::new(engine.clone(), IngestContext::new(engine.clone()), bind)`
  under the same token.
- **Agent pushes H.264/AAC via RTMP** (preferred: audio works) to
  `rtmp://server:1935/live/<agent_id>`, keyframe interval <= the 2 s HLS target
  (e.g. `-g 60` at 30 fps). RTSP ANNOUNCE to
  `rtsp://server:8554/live/<agent_id>` is an alternative but video-only in
  practice.
- **HLS is served by axum from disk.** Files land under
  `<hls_root>/live/<agent_id>/{master.m3u8,index.m3u8,segN.ts}`. Serve them
  read-only with short cache lifetimes; account for the reconnect overwrite.
- **RTSP for HA/ONVIF clients** at `rtsp://server:8554/live/<agent_id>`:
  H.264/H.265 video only, TCP-interleaved or UDP.
- **ONVIF still needs a facade.** arcly supplies discovery only. Implement
  WS-Discovery plus the SOAP device/media endpoints and map `GetStreamUri` to
  the RTSP URL above.
- **Auth.** Publish gate: `TokenAuthenticator::new(secret)`; clients append
  `?token=<signed>` to the RTMP stream name or RTSP URI. Mint with
  `arcly-prototype --token <secret> --mint-token live/<id>`. For play gating,
  wire `EgressGate` into both servers (arcly does not do this through the engine
  authenticator).

## What the integration agent must know

- Pin exactly `arcly-stream = "=0.8.3"`; do not float.
- `package_to` already primes the packager from `replay_buffer()` (cached
  video/audio CONFIG + GOP), so a packager that attaches after the first
  keyframe still gets a decodable segment. Do not subscribe manually instead.
- `Engine::list_streams(&AppName)` is the discovery point; `get_stream` can fail
  in the same tick as list (publish/end race). Treat that as "not yet" and let
  the next 250 ms tick retry.
- HLS cuts only on keyframes. A publisher with no keyframes produces no
  segments; a GOP longer than the target produces longer segments.
- RTSP egress and ingest are both video-only in this version. Do not promise
  RTSP audio to consumers.
- RTSP ingest AAC is dropped without an error to the publisher. Prefer RTMP for
  any stream that must carry audio.
- The HLS packager is not crash-persistent; after a process restart live streams
  are rediscovered and packaging restarts at `seg0.ts`.
- `scripts/prototype.sh` is the regression harness: it needs ffmpeg/ffprobe with
  libx264+AAC, `mnice`, and ports 1935/8554 free.

## Verification performed

```text
cargo test    (debug)                    7 passed, 0 failed
cargo clippy --all-targets -D warnings   clean
scripts/prototype.sh (release)           GATE: PASS, exit 0
```

All cargo commands ran under `~/.local/bin/mnice`; full output is appended to
`~/.cache/larg-logs/2026-11-28.log`.

## Independent rerun (overwatch)

The gate was rerun by the overwatch session after the agent completed:

```text
control-positive                 PASS
control-negative                 PASS
listeners                        PASS
rtmp-to-hls                      PASS         2 segments under live/cam
hls-start-latency                INFO         4241 ms
hls-video                        PASS         exactly one video:h264
hls-audio                        PASS         exactly one audio:aac
hls-duration                     PASS         4.015s (sum of ffprobed .ts durations)
rtsp-egress-video                PASS         video:h264
rtsp-egress-audio                ABSENT       video-only
rtsp-announce                    PASS         H.264+AAC ANNOUNCE produced live/cam2 HLS
rtsp-announce-audio              ABSENT       video only
resources                        INFO         RSS 9224 kB, CPU 1.0%
sigterm                          PASS         exited 0 in 8 ms
no-orphans                       PASS
GATE: PASS
```

`cargo test` rerun: 7 passed, 0 failed.
