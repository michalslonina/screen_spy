# Limits report — vendored arcly-stream fork

Validation of three limits against the CURRENT vendored fork, not crates.io:
`/home/af1n/repo/screen_spy/vendor/arcly-stream` (package version still 0.8.3).
Prototype work only: `prototype/arcly-media/`. `vendor/` and `crates/` were not
modified (`git status --short -- vendor crates` is empty).

Gate: `prototype/arcly-media/scripts/limits.sh` — 56 checks, all passing.
Logs: `~/.cache/larg-logs/$(date +%F).log`. Per-run work dir: `~/.cache/ss-tmp/limits-gate-*`.

## Verdict

| # | Limit | Reproduced | Key result |
|---|-------|-----------|------------|
| 1 | RTSP ingest audio dropped | Yes, two ways | (a) ffmpeg H.264+AAC publisher is rejected at audio SETUP: 404, ffmpeg aborts before RECORD, no HLS. (b) A controlled publisher that RECORDs and sends audio RTP on interleaved channel 2 gets 200 throughout and no error, but HLS is video-only. `drain_record` drops every channel != 0. The ANNOUNCE SDP's `config=` is never parsed or cached. |
| 2 | AAC AU > 8191 bytes dropped | Yes | 9000-byte AU -> 0 RTP packets, no error, no counter. 8191-byte AU -> 1 packet of 8207 bytes (ignores MTU). RFC 3640 fragmentation is not reassembled by the fork's depacketizer; a fragmented 9000-byte AU is unrepresentable (13-bit size wraps to 808). |
| 3 | HLS seq restarts on reconnect | Yes | Run 1: playlist references up to `seg11.ts`, `#EXT-X-MEDIA-SEQUENCE:7`. Run 2 same stream key: `#EXT-X-MEDIA-SEQUENCE:0`, playlist references `seg0..seg2`, `seg0.ts` overwritten, `seg11.ts` left stale. Sequence goes backwards. |

## How to re-run

    cd /home/af1n/repo/screen_spy
    ~/.local/bin/mnice prototype/arcly-media/scripts/limits.sh

Exit 0 prints `GATE=PASS checks=56`; any control or assertion failure prints
`GATE=FAIL checks=N failures=M` and exits nonzero. Full output is appended to the daily log.
The script also builds both binaries under `mnice`.

Components:

| File | Purpose |
|------|---------|
| `prototype/arcly-media/src/bin/aac_limits.rs` | L2 checks; prints key=value facts and `AAC_LIMITS=PASS/FAIL` |
| `prototype/arcly-media/src/bin/rtsp_pub.rs` | Controlled RTSP ANNOUNCE/SETUP/RECORD publisher: real H.264 on channel 0, AAC-hbr RTP on channel 2 |
| `prototype/arcly-media/scripts/limits.sh` | Controls, all three limits, source pinpoints |

Known-positive controls: ffmpeg sample with H.264+AAC, probed as both Matroska and MPEG-TS;
RTMP H.264+AAC publish produces HLS with h264 and aac (proves the probe sees audio).
Known-negative controls: ffprobe on a missing file must fail; a valid 8191-byte AU must
packetize while 9000 must not.

---

## Limit 1 — RTSP ingest audio

### Empirical result

(a) ffmpeg 8.0.1, H.264+AAC over RTSP/TCP. ANNOUNCE is accepted, video SETUP is accepted,
then the audio SETUP (`streamid=1`) is refused:

    [rtsp @ ...] method SETUP failed: 404Not Found
    [out#0/rtsp @ ...] Could not write header (incorrect codec parameters ?): Server returned 404 Not Found

ffmpeg exits 8; RECORD is never sent; no HLS directory is created. The track is not merely
dropped downstream — it is refused at SETUP, and a standard publisher gives up.

(b) Controlled publisher (`rtsp_pub`) ANNOUNCEs video+AAC, SETUPs video, RECORDs, then sends
real H.264 RTP on channel 0 and valid AAC-hbr RTP on channel 2:

    ANNOUNCE=200
    SETUP_VIDEO=200
    SETUP_AUDIO=404
    RECORD=200
    VIDEO_PACKETS=174
    AUDIO_PACKETS=360
    PUBLISH=DONE

The origin logs `rtsp ingest (RECORD/TCP) started stream=live/cam2 codec=H264` and the probe of
the resulting `seg*.ts` is h264 only — no aac. The publisher received 200 for RECORD and no
error for 360 audio packets: the drop is silent.

### Code path

| Location | Behavior |
|----------|----------|
| `vendor/arcly-stream/src/protocol/rtsp/egress.rs:481-483` | ANNOUNCE parses SDP but caches only `announce_config = sdp.video_config_annexb()` |
| `vendor/arcly-stream/src/protocol/rtsp/sdp.rs:9-28` | `MediaDescription` has payload_type, encoding, clock_rate, aac_size_length, aac_index_length, control, sprop_sets — no `config=` field |
| `sdp.rs:70-97` | `a=fmtp` parser reads `sizelength=`, `indexlength=`, `sprop-*`; it ignores `config=<AudioSpecificConfig hex>` |
| `sdp.rs:141-153` | `video_config_annexb()` only; `sdp.rs:156-163` has `has_aac_audio()` but no audio-config accessor |
| `egress.rs:489-525` | RECORD takes only `video_udp.take()`; `record`/`record_udp` receive no audio transport |
| `egress.rs:573-582` | Publisher audio SETUP requires `playback.get_stream(k)` to already have an AAC track; a fresh publisher is not in the registry until RECORD -> 404 |
| `egress.rs:620-625, 648-653` | SETUP stores `audio_tcp_channel` / `audio_udp` and `audio_setup` — but they are only read by the player path (`egress.rs:690-693`) |
| `egress.rs:883-934` | `drain_record` parses interleaved frames; `egress.rs:904: if frame.channel != 0 { continue; }` |
| `egress.rs:727, 759` | `record` / `record_udp` are video-only (`VideoDepack`) |
| `packager/mpegts.rs:197-205, 245-248, 308` | `MpegTsMuxer` already wraps raw AAC AUs in ADTS once it has seen the AudioSpecificConfig CONFIG frame |

### Minimal fix sketch

1. `sdp.rs`: add `aac_config: Option<Bytes>` to `MediaDescription`; parse `config=<hex>` in the
   `a=fmtp` loop (hex decode); expose `Sdp::audio_config()`. Also keep `clock_rate` for the RTP
   timestamp conversion.
2. `egress.rs` ANNOUNCE: cache both `announce_video_config` and `announce_audio_config`.
3. `egress.rs` SETUP: for a publisher (`announce_key.is_some()`), accept audio SETUP based on
   the announced SDP, not the playback registry. Keep the current 404 guard for the player
   path. Without this, ffmpeg never reaches RECORD.
4. RECORD: take both transports; pass the audio TCP interleaved channel (or UDP socket) and an
   `AacDepacketizer::with_lengths(size, index)` into `record`/`record_udp`. In `drain_record`,
   demux by channel (recommended) or payload type/SSRC, depacketize audio payloads, convert the
   RTP timestamp with the SDP clock rate to ms, and publish `MediaFrame::new_audio(...)`.
5. Publish an AAC CONFIG frame (`CodecId::AAC`, the ASC bytes) before the first audio AU;
   `MpegTsMuxer` then ADTS-wraps each AU.

### Risks

- RTP timestamp -> ms: 32-bit wrap, initial offset, and jitter; clamp to monotonic.
- One packet may carry several AAC AUs (`indexlength`); `AacDepacketizer::push` already returns
  a Vec, but the caller must preserve order.
- Fragment reassembly is required if the publisher fragments (see Limit 2); the depacketizer is
  currently stateless.
- Audio CONFIG must precede the first audio frame, or the muxer passes raw AUs through without
  ADTS framing.
- The SETUP role split must not weaken the player-side 404 when no AAC config is cached.
- `record_udp` currently selects only `video_udp`; adding a second socket means selecting both.

---

## Limit 2 — oversized AAC access units

### Empirical result (`aac-limits`)

| Case | Result |
|------|--------|
| 3-byte AU | 1 packet |
| 8191-byte AU (AAC-hbr max) | 1 packet, 8207 bytes, exceeding the 1400-byte MTU argument (mtu is ignored) |
| 8191-byte AU round-trip | 1 AU, 8191 bytes — works |
| 9000-byte AU | 0 packets, no error, no counter (`AacPacketizer` returns early) |
| 13-bit size field for 9000 | encodes as 808 (9000 & 0x1FFF) |
| RFC-shaped 8000-byte AU in 6 fragments | 6 RTP packets produced; fork depacketizer emits 0 AUs, 6 errors |
| RFC-shaped 9000-byte AU | declared size wraps to 808; fork depacketizer emits 808-byte chunks (misparse) |

### RFC 3640 rules (with mandates)

| Rule | Section | Text |
|------|---------|------|
| AU-headers-length is a 2-octet bit count; exactly one AU-header per AU (fragment) | 3.2.1 | "the AU-headers-length is a two octet field that specifies the length in bits of the immediately following AU-headers" · "Each AU-header is associated with a single Access Unit (fragment)" |
| AU-size is the whole AU, not the fragment | 3.2.1.1 | "When the AU-size is associated with an AU fragment, the AU size indicates the size of the entire AU and not the size of the fragment." |
| One packet: complete AUs or one fragment; same timestamp; sequence increments; marker only on the last fragment | 3.2.3.1 | "A packet SHALL carry either one or more complete Access Units, or a single fragment of an Access Unit. Fragments of the same Access Unit have the same time stamp but different RTP sequence numbers. The marker bit in the RTP header is 1 on the last fragment of an Access Unit, and 0 on all other fragments." |
| AAC-hbr maximum frame size 8191 octets; 13-bit AU-size; AU-Index = 0; 16-bit AU-headers-length | 3.3.6 | "The maximum size of an AAC frame in this mode is 8191 octets." · "To code the maximum size of an AAC frame requires 13 bits. Therefore … 13 bits are allocated to the AU-size, and 3 bits to the AU-Index(-delta) field." · "Each AU-Index field MUST be coded with the value 0. In the AU Header Section, the concatenated AU-headers MUST be preceded by the 16-bit AU-headers-length field" |

Consequence: a 9000-byte AAC AU is not representable in AAC-hbr at all. Its size cannot fit
the 13-bit AU-size, and 3.3.6 caps an AAC frame at 8191. No standards-compliant fragmentation
can carry it, so ffmpeg cannot consume it.

### What ffmpeg accepts (`libavformat/rtpdec_mpeg4.c`, bundled copy at `~/.cache/ss-tmp/rfc/`)

| Line | Behavior |
|------|----------|
| :37 | `MAX_AAC_HBR_FRAME_SIZE 8191` |
| :141 | `au_headers_length == 0` is rejected |
| :222 | fragmentation branch only when `nb_au_headers == 1 && len < au_headers[0].size` |
| :226 | first fragment: declared size > 8191 -> Invalid AU size |
| :235-237 | fragments must share timestamp and declared size; accumulation capped at 8191 |
| :247 | without `RTP_FLAG_MARKER` the packet is buffered (EAGAIN) |
| :250-253 | marker set but bytes missing -> Missed some packets, discarding frame |
| :269+ | non-fragmented path has no 8191 check (packet-size limits still apply) |

`rtpdec.h:37` sets `RTP_MAX_PACKET_LENGTH 8192`. An 8191-byte AU plus 12-byte RTP and 4-byte
AU headers is 8207 bytes, so even the legal maximum must be fragmented to fit a receiver packet
buffer/MTU. ffmpeg's fragmentation branch is the RFC 3640 shape and reassembles correctly when
every fragment carries the full AU size, the same timestamp, and the marker only on the last.

VLC/live555's `MPEG4GenericRTPSource` was not exercised by this gate; it is reported to handle
marker-based continuation but clamps AU size to received data and has no explicit >8191 case.
ffmpeg is the verified receiver here.

### Minimal fix sketch

1. Make the drop loud. Change `AacPacketizer::packetize_into` to return
   `Result<(), PacketizeError>` (or add `try_packetize_into`) and return
   `AuTooLarge { size, max: 8191 }`. Log/count at the caller. Do not attempt to fragment it.
2. Enforce <=8191 upstream. AAC-LC frames are normally <=1536 bytes; a 9000-byte AU indicates
   a misconfigured/malformed source. Reject or log it at the ingest boundary rather than silently
   producing a gap.
3. RFC-compliant MTU fragmentation for AUs <=8191 in `packetize_into`:
   - fragment payload size = `mtu - 12` (RTP) `- 2` (AU-headers-length) `- 2` (AU-header)
     (subtract UDP/IP too if the MTU refers to the wire);
   - every fragment: AU-headers-length = 16, AU-header = `(full_au_len << 3) | 0`;
   - same timestamp, consecutive RTP sequence numbers, marker 1 only on the last fragment;
   - never use index interleaving; AU-Index stays 0.
4. Make `AacDepacketizer` stateful (or add `push_packet(header, payload)`): keep
   `(timestamp, full_size, buffer)` across fragments; emit only on marker when
   `buffer.len() == full_size`; reject size > 8191; discard on timestamp/size mismatch; cap
   buffer at 8191. Keep the existing stateless `push` for callers that want single-packet
   parsing, or make the stateful entry point the new API.

### Risks

- Changing `packetize_into`'s signature is a public API break in the fork; a `try_` variant is
  less disruptive but callers must use it.
- MTU must include RTP + AU headers; using 1400 as "payload" is safe for TCP-interleaved,
  but UDP/IP headers must be subtracted if the value is a wire MTU.
- Receivers vary: ffmpeg is correct with RFC fragmentation; VLC/live555 support may be partial.
  Fragmentation is still required for legal AUs larger than a packet.
- Stateful reassembly must handle packet loss and reordering without emitting corrupt AUs.
- `sizelength` is fixed at 13 for AAC-hbr; a sender using another width needs
  `with_lengths` matching the SDP.

---

## Limit 3 — HLS segment numbering across reconnects

### Empirical result

Both publishes use the same RTMP stream key, 24 s then 6 s:

| Run | Playlist max segment | `#EXT-X-MEDIA-SEQUENCE` | `seg0.ts` |
|-----|---------------------|--------------------------|-----------|
| 1 | `seg11.ts` | 7 | inode 12191451, mtime 1795946471 |
| 2 | `seg2.ts` | 0 | inode 12191451 (reused), mtime 1795946495 |

After run 2, `seg0.ts` has been overwritten, the playlist goes backwards to sequence 0, and
`seg11.ts` remains on disk as an orphan. A client that cached the run-1 playlist sees segment
URIs reused with different content.

### Code path

| Location | Behavior |
|----------|----------|
| `vendor/arcly-stream/src/packager/engine.rs:44` | `SegmentEngine::new` sets `seq: 0` |
| `vendor/arcly-stream/src/packager/engine.rs` (`segment_uri`) | names segments `seg{seq}.{ext}` |
| `vendor/arcly-stream/src/packager/mod.rs:410` | after a successful cut: `self.engine.seq += 1;` |
| `vendor/arcly-stream/src/packager/playlist.rs:66` | `HlsPlaylist::new` sets `media_sequence: 0`; `push()` adopts the first segment's seq |
| `vendor/arcly-stream/src/packager/mod.rs` (`HlsSegmenter::new`) | constructor takes no start sequence |
| `crates/media/src/lib.rs:391-432` | `supervise()` creates one `HlsSegmenter::new(MpegTsMuxer::new(), FsStorage::new(dir), prefix, HLS_TARGET_SECS, HLS_WINDOW)` per live stream — a fresh engine at seq 0 on every reconnect |
| `crates/media/src/lib.rs:49,51,491` | `HLS_TARGET_SECS = 2`, `HLS_WINDOW = 5`, `hls_prefix(agent_id) = live/<agent_id>` |

The counter is per-`HlsSegmenter` instance, and a `HlsSegmenter` lives only as long as one
publish. Nothing in the constructor or caller consults existing segments.

### Minimal fix sketch

Fork side:

- Add `HlsSegmenter::with_start_seq(muxer, storage, prefix, target, window, start_seq: u64)`
  (or a builder `.start_sequence(n)`), keeping `new` as `with_start_seq(..., 0)`.
- Seed both `SegmentEngine.seq` and the initial `HlsPlaylist.media_sequence` with `start_seq`
  (the playlist currently adopts the first segment's seq, so seeding the engine is sufficient
  for the normal write path, but seed the playlist explicitly for any pre-roll playlist write).
- Optionally expose `SegmentEngine::set_seq` for a caller that knows the value.

Caller side (`crates/media/src/lib.rs`, `supervise`):

    let prefix = hls_prefix(stream_id.as_str());
    let start = scan_next_segment_seq(&hls_dir.join(&prefix)).unwrap_or(0);
    let mut packager = HlsSegmenter::with_start_seq(
        MpegTsMuxer::new(), FsStorage::new(dir), prefix,
        HLS_TARGET_SECS, HLS_WINDOW, start,
    );

`scan_next_segment_seq` reads `segN.ts` names in the prefix directory, ignores unparsable names,
and returns `max(N) + 1`. This survives agent restarts and process restarts. Alternative: keep a
per-agent `AtomicU64`/`HashMap<StreamId, u64>` in `supervise`; it is simpler but resets on
restart unless persisted, reproducing the same bug after a process restart.

### Risks

- Stale segments from earlier runs keep the numbering moving forward (desired) but remain on disk
  as orphans. Delete below the new start only after the scan, or leave them; they are not
  referenced by the new playlist.
- Directory scan + writer has a TOCTOU window; acceptable when exactly one packager owns a
  prefix (the current design), unsafe if two origins share an HLS root.
- A malicious/very large `segN.ts` name could inflate the counter; cap or parse defensively.
- `#EXT-X-MEDIA-SEQUENCE` must never decrease. Seeding the engine before the first cut and
  letting the playlist adopt the first segment's seq preserves that.
- Changing the numbering does not fix clients that already cached a playlist from the old run;
  monotonic segment URIs prevent the next collision.

---

## Note vs the earlier crates.io-0.8.3 gate

The earlier `REPORT.md` (crates.io 0.8.3) observed an RTMP/HLS audio path and an RTSP publisher
that reached RECORD with video-only HLS. The vendored fork now rejects a publisher's audio SETUP
with 404 because of the playback-registry guard at `egress.rs:573-582`; ffmpeg therefore aborts
before RECORD. Both facts are true at different layers: the SETUP refusal is new/current, and the
RECORD-layer `channel != 0` drop remains. Any fix must address both to make ffmpeg H.264+AAC
RTSP ingest work end to end.
