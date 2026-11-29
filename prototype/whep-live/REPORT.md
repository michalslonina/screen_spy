# WHEP live playback — assumptions gate (task #22)

**Verdict: PASS.** arcly's kernel WHEP signaling plus `arcly-stream-webrtc 0.3.1`
(str0m) delivers the live H.264 stream to a real str0m WHEP viewer: ICE+DTLS
connected, decrypted H.264 RTP, monotonic sequence numbers, SPS/PPS/IDR/non-IDR
observed, ~35 fps, first RTP in ~90 ms. Verified independently: two consecutive
clean runs of `gate.sh`, all 20 check lines PASS each time.

Run: `prototype/whep-live/gate.sh` (`whep-live serve|view|probe|selfcheck`).

## Pinned versions

- `arcly-stream` 0.8.3 (vendored fork)
- `arcly-stream-webrtc` `=0.3.1` (crates.io; WHEP egress marked experimental)
- `str0m` `=0.19.0` (`default-features = false`, `aws-lc-rs`), aws-lc-rs 1.19.0

str0m and aws-lc-rs build cleanly here; no vendoring or workaround needed.

## Measured (5 s viewer window, 640x360@30 testsrc2, libx264 ultrafast)

| run | first RTP | packets | frames | fps | seq viol | wrong PT | NAL | server CPU | gate wall |
|-----|-----------|---------|--------|-----|----------|----------|-----|------------|-----------|
| 3425855 | 89 ms | 1352 | 176 | 35.19 | 0 | 0 | 1,5,6,7,8 | 3.28 % | 7033 ms |
| 3426589 | 87 ms | 1328 | 173 | 34.57 | 0 | 0 | 1,5,6,7,8 | 3.47 % | 6797 ms |

Observed fps exceeds the publisher's nominal 30 because it counts access units
per measured window, not a transport duplication: sequence numbers are strictly
monotonic. Server CPU is the WHEP host process only.

Controls, every run: analyzer selfcheck (synthetic AU stream -> exactly 3
frames/5 packets, NAL {1,5,7,8}; wrong PT ignored; backward seq flagged; 2^16
wrap accepted), wrong token -> 401 with no answer, garbage offer -> 400 with no
answer, and pgrep finds no ffmpeg/server left after teardown.

## Observed behaviour / surprises

- `Event::MediaData` never fires in RTP mode; the viewer counts frames from the
  RTP marker bit (one marker per access unit), which is authoritative here.
- Trickle ICE works: offer without a candidate, PATCH after the answer
  (`parse_trickle` -> `add_remote_candidate`), then the viewer adds its
  candidate; PATCH answers 200. DELETE answers 200 and drops the transport.

## Limitations

- **Video only.** The kernel sends H.264 and Opus-only audio; AAC source audio
  is skipped by design (no browser decodes AAC over a WebRTC Opus PT).
- Loopback host candidates only; no STUN/TURN, loss, reorder, NAT, or RTX test.
- Not browser-validated: str0m-to-str0m only. Chrome/Safari interop unproven.
- One ephemeral UDP port per session, bound inside `answer()`; a remote viewer
  needs `bind_ip` reachable and the ephemeral range open.

## Companion-crate seams the integration must handle

1. `answer()` is synchronous, binds the UDP socket, spawns the driver, and
   reports failure only as an **empty SDP string** — the host must turn that
   into 400 (the kernel returns `Ok`).
2. `fingerprint()`/`ice_credentials()` are stubs; use str0m's answer SDP only.
3. No `close()`: teardown = abort the pump and drop the last transport `Arc`.
4. `recv_rtcp` end-of-peer is heuristic (2 s grace); a viewer that dies early
   is not detected there. Integration needs its own session reaper/idle timeout.
5. `send_rtp` silently drops when the driver channel is absent; no drop counters.
6. `add_remote_candidate` no-ops before the driver exists and expects the value
   without `candidate:`; filter end-of-candidates entries.
7. Binding happens in `answer()`; a bind failure is indistinguishable from a bad
   offer, and there is no port-range control.
8. Codec negotiation is fixed to H.264+Opus; an offer without H.264 must be
   rejected by the host or yields no usable stream.

## Integration design

- Routes on the control server (agent-scoped playback token in the path):
  `POST /media/whep/{agent}/{token}` -> 201 + `Location`, `Content-Type:
  application/sdp`; `PATCH /media/whep/{agent}/{token}/{session}` for trickle;
  `DELETE` to tear down.
- Config under `[media]`: `webrtc_enabled` (default false) and `webrtc_bind_ip`
  (a viewer-reachable host address; required when enabled). Reuse the existing
  playback-token domain and TTL.
- Auth: `verify_playback_token` at the HTTP layer plus arcly's `EgressGate`;
  master/publish/other-agent tokens rejected, 401 without an answer SDP.
- Session map with reaping when the pump ends and an idle timeout; DELETE aborts
  the pump and drops the transport.
- Test support: `whep-probe` binary in `screen-spy-tests` for the e2e gate, route
  negatives in the single harness executable; `whep_url` in media info carrying
  the scoped playback token.
