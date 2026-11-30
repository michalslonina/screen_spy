# screen-spy

Self-hosted screen recorder and remote monitor for family-owned machines.
An agent captures the screen into long-GOP VP9/Opus WebM segments; a control
server provides a browser live view, capture controls, logs, and segment
downloads.

**Use it on devices you own and administer, and tell the people using them.**
This is a parental-oversight tool, not a stealth product. Audio recording law
varies by jurisdiction.

## Why not an existing tool?

| Category | Projects | Gap |
|---|---|---|
| Always-on / searchable capture | [Microsoft Recall](https://support.microsoft.com/windows/recall), [Rewind](https://www.rewind.ai/), [OpenRecall](https://github.com/openrecall/openrecall), [Screenpipe](https://screenpi.pe/) | Snapshots for search, not compressed video; no fleet control or live A/V |
| Usage tracking | [ActivityWatch](https://activitywatch.net/) | No screen/video content |
| Recorders | [OBS](https://obsproject.com/) + [obs-websocket](https://github.com/obsproject/obs-websocket), [ffmpeg x11grab](https://ffmpeg.org/), [wl-screenrec](https://github.com/russelltg/wl-screenrec), [gpu-screen-recorder](https://git.dec05eba.com/gpu-screen-recorder/about/) | Interactive/manual; no unattended 1 fps archive, retention, or agent fleet |
| Remote desktop | [MeshCentral](https://meshcentral.com/), [RustDesk](https://rustdesk.com/), VNC, xpra | Live sessions; recording only while connected |
| Parental controls | [Qustodio](https://www.qustodio.com/), [Bark](https://www.bark.us/), [Family Link](https://families.google.com/familylink/), [Microsoft Family Safety](https://family.microsoft.com/), Apple Screen Time, [Malcontent](https://gitlab.gnome.org/pwithnall/malcontent), [Timekpr-nExT](https://launchpad.net/timekpr-next) | Filtering/time limits/alerts, no local video evidence |
| Monitoring products | [KidLogger](https://kidlogger.net/), Hubstaff, ActivTrak, Teramind, Veriato | Proprietary, screenshot-oriented, often stealth/employee framing |
| Network filters | [AdGuard Home](https://adguard.com/adguard-home/overview.html), [NextDNS](https://nextdns.io/), Pi-hole | Block domains; nothing recorded locally |

screen-spy combines the parts none of them pair: unattended long-GOP archival,
a small agent fleet, on-demand live A/V, remote commands/logs/segment retrieval,
and self-hosted retention.

## Design

```
kid laptop: xcap -> capture thread -> VP9 encoder (ffmpeg stdin) -> segments/*.webm
                         |                                          |
                         +-> JPEG frames + PCM audio -> WebSocket -> server -> browser
                         +-> SQLite segment catalog
server: agent hub (/agent), UI (/ws), REST API, embedded HTML
```

- Archive runs at `capture_fps` (default 1), independent of live view.
- One VP9 keyframe per segment (`-g`/`-keyint_min` = fps × segment seconds + 1),
  screen-content tuning. Duplicate frames cost almost nothing; a 10-minute
  segment is one keyframe plus tiny inter frames.
- Live view runs at up to 15 fps: JPEG frames and raw s16le/48 kHz stereo audio,
  separate from the archive so watching does not inflate stored video.
- Snapshots reuse the capture thread and JPEG encoder. A request wakes the
  capture loop within ~50 ms even while paused, instead of waiting for the next
  1 fps archival frame.
- The server-side MQTT bridge (off by default) publishes Home Assistant
  discovery, state, availability, and a still camera. See
  [docs/home-assistant.md](docs/home-assistant.md).
- Linux audio is captured from the default sink monitor (`parec`, `pw-record`
  fallback), encoded to Opus 32 kbps, and muxed into the WebM segment at
  finalize. VP9 + Opus is royalty-free and plays directly in browsers.
- Segments and events live in SQLite; retention sweeps by age and total bytes.
- Agents dial out, so kids' machines expose no ports.

## Platform matrix

| | Linux | Windows | macOS |
|---|---|---|---|
| Capture | X11 and Wayland portal | `xcap` | `xcap` + Screen Recording permission |
| Loopback audio | automatic (Pulse/PipeWire monitor) | set `[audio].command` | set `[audio].command` (BlackHole/ScreenCaptureKit) |
| Encoders | ffmpeg VP9 (AV1/H.265/H.264 fallback) | same | same |
| Service | systemd user unit | Task Scheduler/NSSM | launchd (manual) |

Wayland shows the portal's screen-share prompt; X11 does not. On GNOME, restore
the screencast token to avoid re-approving after restarts.

## Quick start

```sh
cargo build --release
./target/release/screen-spy-server --init-config     # prints a token
./target/release/screen-spy-agent  --init-config     # writes agent.toml
# put the same token in ~/.config/screen-spy/agent.toml
# set server_url = "ws://SERVER:8787/agent"
./target/release/screen-spy-server
./target/release/screen-spy-agent
```

Open `http://SERVER:8787/?token=TOKEN`. The UI stores the token in
`localStorage` and strips it from the address bar. Segment downloads use a
short-lived `?token=` link because browser links cannot send headers.

Checks:

```sh
screen-spy-agent --list-monitors
screen-spy-agent --self-test 5          # synthetic capture + ffprobe
scripts/verify-compression.sh           # known-negative/positive controls
```

## CLI

`cargo build --release` produces `./target/release/screen-spy`;
`scripts/install.sh` installs it to `~/.local/bin/screen-spy`. Config lives at
`~/.config/screen-spy/cli.toml` (0700 dir, 0600 file; `init` writes it).
Precedence: `--server`/`--token` > `SCREEN_SPY_SERVER`/`SCREEN_SPY_TOKEN` >
config. `--json` prints the raw response.

```sh
screen-spy init --token TOKEN            # --server URL, --force to overwrite
screen-spy pki init-ca --name ca         # private CA: ca.key (0600), ca.crt
screen-spy pki issue --name server --ca ca --server
screen-spy pki issue --name cli --ca ca --client
screen-spy pki show --cert server.crt    # subject, SANs, validity, SHA-256
screen-spy keygen --name client          # self-signed Ed25519 (legacy; prefer pki)
screen-spy health
screen-spy agents
screen-spy status AGENT
screen-spy snapshot AGENT --max-width 1280 --quality 80 -o still.jpg
screen-spy segments AGENT --limit 20
screen-spy logs AGENT --lines 50
screen-spy download AGENT 20261128-120000.webm -o seg.webm
screen-spy command AGENT '{"action":"status"}'
screen-spy live start AGENT --fps 5 --width 960 --quality 60 --audio
screen-spy live stop AGENT
screen-spy media info AGENT
screen-spy media start AGENT --fps 10 --width 1280 --bitrate 2500 [--no-audio]
screen-spy media stop AGENT
```

`-o -` streams bytes to stdout; otherwise the path is printed (snapshots also
print dimensions). HTTP 401/404/502/503 become clear stderr errors and a
nonzero exit.

HTTPS uses the global `--ca-cert`, `--client-cert`, and `--client-key` flags
(or `ca_cert`, `client_cert`, `client_key` in `cli.toml`). Certificate and CA
failures are reported as such, separately from an HTTP 401:

```sh
screen-spy --server https://spy.lan:8787 \
  --ca-cert ~/.config/screen-spy/ca.crt \
  --client-cert ~/.config/screen-spy/cli.crt \
  --client-key ~/.config/screen-spy/cli.key health
```

Use a client identity only when the server sets `client_auth = "optional"` or
`"required"`; a CA alone is enough under `"none"`. Both cert and key must be
configured together. `keygen` still writes a self-signed pair; `pki` is the
CA-issued path used by the server and agents.

## Configuration

`~/.config/screen-spy/agent.toml` (agent `--init-config` writes this):

```toml
server_url = "ws://192.168.0.208:8787/agent"
token = "..."
# agent_id = "benjamin-x260"   # stable key; defaults to hostname
# display_name = "Benjamin"    # UI/MQTT label; defaults to agent_id
monitor = "primary"        # "primary", "all", or index
capture_backend = "auto"   # auto | wayland | x11 | fbgrab | kmsgrab (Linux)
# fb_device = "/dev/fb0"   # only used by capture_backend = "fbgrab"
# drm_device = "/dev/dri/card1"  # only used by capture_backend = "kmsgrab"
# kmsgrab_detile = true    # detile a tiled scanout through the GPU
capture_fps = 1.0
capture_width = 1280
crf = 42
segment_seconds = 600
encoder = "auto"           # libvpx-vp9 | libsvtav1 | libaom-av1 | libx265 | libx264

[audio]
enabled = true
# command = "..."          # raw s16le 48 kHz stereo on stdout; auto on Linux
bitrate_kbps = 32

[retention]
days = 7
max_bytes = 21474836480

[live]
max_fps = 15.0
max_width = 1280
jpeg_quality = 65
timeout_secs = 900

[snapshot]
max_width = 1280           # clamped 320-2560
quality = 80               # clamped 10-95
timeout_ms = 2000          # clamped 100-10000

[media]                    # on-demand RTMP H.264/AAC publisher
fps = 10                   # clamped 1-30
max_width = 1280           # clamped 320-3840
bitrate_kbps = 2500        # clamped 200-20000
audio = true               # falls back to video-only when capture is unavailable
preset = "ultrafast"
gop_secs = 2               # clamped 1-10
audio_bitrate_kbps = 128

[tls]                      # only for wss://; plain ws:// ignores this table
# ca_cert = "/etc/screen-spy/ca.crt"      # required for wss://
# client_cert = "/etc/screen-spy/agent.crt"
# client_key = "/etc/screen-spy/agent.key"
```

`~/.config/screen-spy/server.toml`:

```toml
bind = "0.0.0.0:8787"
token = "..."

[mqtt]                     # off by default; see docs/home-assistant.md
enabled = false
host = "127.0.0.1"
port = 1883
username = ""
password = ""
client_id = "screen-spy-server"
discovery_prefix = "homeassistant"
base_topic = "screen-spy"
snapshot_interval_secs = 0
tls = false                # mqtts://; ca_file/client_cert/client_key in docs/mqtt-tls.md

[media]                    # off by default; see "Live media" below
enabled = false
rtmp_bind = "0.0.0.0:1935"
rtsp_bind = "0.0.0.0:8554"
# rtmps_bind = "0.0.0.0:1936"  # optional TLS RTMP ingest (rtmps://); no plaintext here
# rtsps_bind = "0.0.0.0:8322"  # optional TLS RTSP egress (rtsps://); no plaintext here
# hls_dir = "/home/USER/.local/share/screen-spy/hls"  # platform data dir
# public_base_url = "https://media.example.lan"
# public_rtsp_url = "rtsp://media.example.lan:8554"
# public_rtmp_url = "rtmp://media.example.lan:1935"
# public_rtmps_url = "rtmps://media.example.lan:1936"
# playback_token_ttl_secs = 0  # RTSP playback token lifetime (0 = never expires)

[tls]                      # off by default; plain HTTP/ws stays the default
enabled = false
# cert = "/etc/screen-spy/server.crt"
# key = "/etc/screen-spy/server.key"
# client_ca = "/etc/screen-spy/ca.crt"    # enables client-cert verification
# client_auth = "required"                # none | optional | required
# min_version = "1.2"                     # 1.2 | 1.3

[onvif]                    # off by default; see docs/onvif.md
enabled = false
bind = "0.0.0.0:8080"
# public_base_url = "http://screen-spy.lan:8080"  # required for a wildcard bind
```

Token resolution: `--token` > `SCREEN_SPY_TOKEN` > config file. The server
refuses to start without one.

HTTPS is opt-in. With `[tls].enabled = true`, the control plane serves HTTPS and
agents use `wss://`; the same router, auth, WebSocket, HLS, and snapshot routes
carry over. `cert` and `key` are required, and the server exits on a missing or
invalid file rather than falling back to plaintext. Setting `client_ca` implies
`client_auth = "required"` unless overridden. `optional` accepts a client with
no certificate or a CA-signed one, but a client that presents an invalid
certificate (e.g. from a foreign CA) is still rejected at the handshake — only
the *presence* of a certificate is optional, never its validity. Keep the token
private either way, and use WireGuard or Tailscale for untrusted networks.

```sh
screen-spy pki init-ca --name ca --dir ~/.config/screen-spy
screen-spy pki issue --name server --ca ca --server \
  --san spy.lan --san-ip 192.168.0.208 --dir ~/.config/screen-spy
screen-spy pki issue --name agent --ca ca --client --dir ~/.config/screen-spy
```

RTSP remains plaintext by default even when the control plane uses TLS. Set
`[media].rtmps_bind` / `[media].rtsps_bind` to serve the live-media plane over
TLS (see "Live media" and `docs/media-tls.md`); those TLS ports reuse
`[tls].cert`/`[tls].key` and never accept plaintext. Under
`client_auth = "required"`, HLS and Home Assistant consumers that cannot present
a client certificate are rejected; prefer `optional` or a TLS-terminating proxy
for those clients.

## Protocol

WebSocket JSON control frames plus binary media frames.

| Endpoint | Direction | Messages |
|---|---|---|
| `/agent` | agent → server | `hello`, `status`, `response`, `event`, `pong` |
| `/agent` | server → agent | `welcome`, `command`, `ping`, `goodbye` |
| `/ws?token=` | UI → server | `watch`, `unwatch`, `command`, `ping` |
| `/ws?token=` | server → UI | `hello`, `agents`, `watch_ok`, `command_result`, `agent_event`, `error`, `pong` |

Commands: `status`, `set_capture{fps,crf,width,paused}`, `screenshot{max_width,
quality}`, `start_live{fps,max_width,jpeg_quality,audio}`, `stop_live`,
`start_media{publish_url,fps,max_width,bitrate_kbps,audio}`, `stop_media`,
`list_segments{limit}`, `get_logs{lines}`, `fetch_segment{name,transfer_id}`,
`set_retention{days,max_bytes}`. `start_media` is normally issued by the server,
which mints the URL; agents reject a URL that is not `rtmp://`/`rtmps://` or does
not carry the agent id in its stream path.

`screenshot` returns `{jpeg_base64, ts_ms, width, height}`. Missing
`max_width`/`quality` use the agent's `[snapshot]` defaults; both are clamped.

Binary frames:

| Kind | Layout |
|---|---|
| 1 live video | `u8 kind`, `u64 BE ts_ms`, JPEG |
| 2 live audio | `u8 kind`, `u64 BE ts_ms`, s16le/48k/stereo |
| 3 file chunk | `u8 kind`, `u64 BE transfer_id`, `u32 BE seq`, bytes |
| 4 file end | `u8 kind`, `u64 BE transfer_id`, `u8 error` |

REST (Bearer or `?token=`): `GET /health` (open), `GET /api/agents`,
`GET /api/agents/{id}/segments`, `GET /api/agents/{id}/logs`,
`GET /api/agents/{id}/snapshot?max_width=&quality=`,
`GET /api/agents/{id}/segments/{name}`, `GET /api/agents/{id}/media`,
`POST /api/agents/{id}/media/start` (optional `{fps,max_width,bitrate_kbps,
audio}` body), `POST /api/agents/{id}/media/stop`,
`POST /api/agents/{id}/command` with a command JSON body. The snapshot endpoint
returns `image/jpeg` with `Cache-Control: no-store`; invalid or missing query
values fall back to the agent defaults, and failures return a JSON error.

## Live media

Off by default (`[media].enabled = false`). When enabled the server runs an
RTMP ingest listener, an HLS packager per live stream, and an RTSP server.

`screen-spy-server --mint-media-token AGENT_ID` prints a one-hour publish
token (the server shared token is also accepted). Publish H.264 + AAC:

```sh
ffmpeg -re -i input.mp4 -c:v libx264 -c:a aac -f flv \
  "rtmp://SERVER:1935/live/AGENT_ID?token=PUBLISH_TOKEN"
```

Playback:

- HLS: `https://SERVER:8787/media/hls/AGENT_ID/PLAYBACK_TOKEN/index.m3u8`
  (H.264 + AAC). The token is in the path because media players cannot send an
  `Authorization` header; it is the agent-scoped playback token, never the
  master token, and the URL must be treated as a secret.
- RTSP: `rtsp://AGENT_ID:TOKEN@SERVER:8554/live/AGENT_ID` (H.264 + AAC when
  the publisher sends audio). The URLs the server returns carry a signed,
  agent-scoped playback token as the Basic-auth password (username is the agent
  id) — not the server token — so a URL handed to a viewer cannot be replayed
  against another agent. Playback tokens are signed under their own domain, so
  one is not accepted as a publish credential: a viewer URL cannot be used to
  push video into that agent's stream. `?token=TOKEN` remains the documented
  fallback for
  clients that cannot send Basic auth (ffmpeg and Home Assistant send Basic
  automatically). The token is enforced on DESCRIBE, SETUP, and PLAY; an
  unauthenticated DESCRIBE gets a 401 with the Basic challenge and no SDP. The
  master server token still works as an admin/back-compat path. By default
  (`[media].playback_token_ttl_secs = 0`) the signed token never expires, so a
  Home Assistant Generic Camera URL copied once keeps working; a positive value
  expires it that many seconds after minting (re-copy the URL), and revoking a
  non-expiring token means rotating the server token. The vendored arcly-stream
  fork carries the AAC track as RFC 3640 AAC-hbr over TCP-interleaved or UDP
  transport on both egress and ANNOUNCE ingest.
- WHEP (WebRTC): `https://SERVER:8787/media/whep/AGENT_ID/PLAYBACK_TOKEN`,
  video only (H.264; the source AAC audio is not transcoded to Opus). Optional
  and off by default: build with `--features screen-spy-server/webrtc`, then set
  `[media].webrtc_enabled = true` and `[media].webrtc_bind_ip` to an address a
  viewer can reach; the server advertises that host as its ICE candidate and
  binds one ephemeral UDP port per session, so open the ephemeral UDP range to
  viewers. Signaling is `POST` (SDP offer, 201 + `Location`), `PATCH` (trickle
  ICE), and `DELETE`. The same agent-scoped playback token is enforced; the
  master token, a publish token, and another agent's playback token are all
  rejected with 401 and no SDP answer.
- `GET /api/agents/{id}/media` (auth) returns `hls_url`, `rtsp_url`,
  `snapshot_url`, `whep_url` (only with WHEP enabled), explicit `audio: {hls:
  true, rtsp: true}` flags, and the agent's current `media_status` (active, fps,
  frames_sent, last_error; never a URL). `hls_url` and `whep_url` embed the
  signed, agent-scoped playback token in the path (media elements cannot send
  auth), `snapshot_url` carries it as `?token=`, and `rtsp_url` embeds it as
  Basic userinfo — none of them carries the master token.

An agent with ffmpeg on `PATH` can publish without a manual publisher. With
`[media].enabled = true` on the server:

```sh
curl -X POST -H 'content-type: application/json' -d '{}' \
  "http://SERVER:8787/api/agents/AGENT_ID/media/start?token=TOKEN"
curl -X POST "http://SERVER:8787/api/agents/AGENT_ID/media/stop?token=TOKEN"
```

The agent captures even while archival `paused = true`, resizes to the requested
width, and pipes RGB24 into ffmpeg. It captures s16le/48 kHz/stereo audio and
feeds ffmpeg over a loopback TCP socket (`tcp://127.0.0.1:PORT`); if no audio
source is available it publishes video-only and reports why in `last_error`.
`audio=false` skips the audio input entirely. The server mints a 24-hour publish
token when `public_rtmp_url` is set, else derives the host from the request
`Host` or `rtmp_bind`. The URL and token never appear in logs or status JSON.
Starting the same settings twice is idempotent; changing them restarts ffmpeg.

With `public_base_url` / `public_rtsp_url` set, URLs are absolute; otherwise
the API returns a relative HLS path and derives the RTSP host from the request.
Ports 1935/8554 and the HLS route serve live media — firewall them to the
LAN/VPN. HLS playback embeds the signed, agent-scoped playback token in the
path (browser media elements cannot send auth); RTSP playback uses the same
token as Basic-auth userinfo (password, or the username alone) with `?token=` as
a fallback, enforced on DESCRIBE, SETUP, and PLAY. The master server token still
plays as an admin/back-compat credential but is never embedded in a URL the
server returns.

### Encrypted media: RTMPS ingest and RTSPS egress

The media plane is plaintext by default. Set `[media].rtmps_bind` to add an
RTMPS (RTMP-over-TLS) ingest listener and `[media].rtsps_bind` to add an RTSPS
(RTSP-over-TLS) egress listener. Each TLS port serves exactly one thing and
**refuses plaintext** — there is no silent downgrade. The plaintext
`rtmp_bind`/`rtsp_bind` stay bound (default), so firewall them when only the
encrypted ports should be reachable. Both TLS ports reuse `[tls].cert` and
`[tls].key`; media TLS is server-auth only (no client certificate). Details are
in [docs/media-tls.md](docs/media-tls.md).

- Ingest: when `rtmps_bind` is set, `publish_url` (used by `POST /media/start`
  and the MQTT `media/start` button) mints `rtmps://…` instead of `rtmp://…`.
  Prefer `public_rtmps_url` to advertise a reachable origin; otherwise the host
  is derived from `rtmps_bind`. ffmpeg supports `rtmps://` natively, so the
  agent's publisher just works.
- Egress: RTSPS is reachable at
  `rtsps://AGENT_ID:TOKEN@SERVER:<rtsps_port>/live/AGENT_ID` with the same Basic
  auth as plaintext RTSP, checked on DESCRIBE, SETUP, and PLAY. **ffmpeg has no
  `rtsps` protocol**, so Home
  Assistant's Generic Camera and ONVIF integrations (both ffmpeg-based) cannot
  play RTSPS; VLC and other RTSP players that speak RTSP-over-TLS can. The
  `rtsp_url` advertised by `GET /api/agents/{id}/media` and ONVIF
  `GetStreamUri` stays plaintext `rtsp://` (and carries the signed,
  agent-scoped playback token) so those ffmpeg consumers keep working.

## Home Assistant

On Home Assistant OS the server itself runs as a Supervisor add-on, defined in
[screen_spy-homeassistant-addon](https://github.com/michalslonina/screen_spy-homeassistant-addon):
add that repository URL under Settings → Add-ons → Add-on Store →
Repositories. The add-on uses host networking, takes the MQTT credentials from
the Supervisor's Mosquitto service, and keeps its token and config in `/data`.
This repository builds its image (`home-assistant-addon/`); see
[docs/home-assistant.md](docs/home-assistant.md#add-on-server-on-home-assistant-os).

The optional MQTT bridge exposes each agent as one Home Assistant device with
availability, capture controls, sensors, snapshot/live buttons, and a
still-image camera. Enable `[mqtt]` on the server; no agent-side MQTT is
needed. Full setup, entity names, payloads, and security notes are in
[docs/home-assistant.md](docs/home-assistant.md).

Alternatively, enable `[onvif]` (and `[media]`) to present the server as a
discoverable ONVIF Profile S camera; Home Assistant's ONVIF integration and
ONVIF NVRs then find it and play the RTSP stream. Each connected agent is one
profile. Details and credentials are in [docs/onvif.md](docs/onvif.md).

## Storage

- Segments: `~/.local/share/screen-spy/segments/*.webm`, indexed in SQLite.
- Data directory and files are `0700`/`0600`.
- Retention deletes by age and total size; orphaned partial segments are
  recovered at startup.
- Archive segments play directly in `mpv`/`ffmpeg`; audio is muxed in.

## Install

```sh
scripts/install.sh
systemctl --user enable --now screen-spy-agent
```

`packaging/system/screen-spy-server.service` is a hardened system unit for a
dedicated host; the `screen-spy-server` package installs it as a system unit
with the binary at `/usr/bin`, the config at `/etc/screen-spy/server.toml` and
state under `/var/lib/screen-spy`. Release packaging is described in
`packaging/README.md`.

Tag releases also carry builds for the other platforms:

| Artifact | Built on | Notes |
|---|---|---|
| `…-linux-x86_64.{deb,rpm,tar.gz}` | Ubuntu 24.04 container | glibc 2.39 floor; the only artifacts exercised by the e2e gates |
| `…-linux-arm64.tar.gz` | Ubuntu 24.04 under QEMU | same glibc floor as x86_64 |
| `…-macos-x86_64.tar.gz` | macOS 15 Intel runner | unsigned: Gatekeeper needs `xattr -d com.apple.quarantine` |
| `…-macos-arm64.tar.gz` | cross-compiled on the Intel runner | same unsigned caveat |
| `…-windows-x86_64.zip` | Windows Server 2022 | MSVC; runtime floor is Windows 10 (xcap's capture API) |

The non-Linux artifacts are build-only: the ffmpeg-driven e2e gates run on
Linux x86_64, so those platforms are compiled and self-tested, not gate-tested.
The agent still needs ffmpeg on `PATH` on every platform.

## Tests

Every test in the workspace is compiled into one executable:

```sh
cargo test --workspace        # builds and runs tests/all.rs
cargo run -p screen-spy-tests # the same runner as a normal binary
```

Each crate exposes its cases through a `test-support` feature; the per-crate
test harnesses and doctests are disabled (`test = false`, `doctest = false`) so
`cargo test` produces exactly one test executable. The runner isolates every
case with `catch_unwind`, prints pass/fail, and exits nonzero on failure.

Default tests open no ports and need no broker. `scripts/media-e2e.sh` is the
live-media gate: it builds release, starts the server on high ports, publishes
synthetic H.264/AAC over RTMP, checks the authenticated HLS route, ffprobes HLS
and RTSP, and asserts a clean SIGTERM with no orphan ffmpeg.
`scripts/agent-media-e2e.sh` is the phase-9b agent gate: a synthetic agent with
a synthetic audio command is started against a real server, `POST /media/start`
drives the agent's own ffmpeg, and the gate proves one H.264 + one AAC over the
authenticated HLS route, H.264 + AAC RTSP, a clean `POST /media/stop` with no
orphan publisher, an `audio=false` round trip, and exit 0 on SIGTERM for both
processes. `scripts/cli-e2e.sh` is the phase-11a CLI gate: it drives the release
`screen-spy` binary through health, wrong-token 401, `init`, `keygen`, a
synthetic agent, snapshot JPEG validation, media start/info/stop, and clean
shutdown with no orphan publisher. `scripts/tls-e2e.sh` is the phase-11b gate:
it generates a CA/server/client PKI, proves CA-signed verification and foreign
CA rejection, runs the server with `client_auth = "required"`, exercises CLI
HTTPS health/agents/snapshot/media, a wss agent, HLS over HTTPS with mTLS, and
plaintext H.264 + AAC RTSP, then repeats HLS with `client_auth = "none"` and a
CA-only client, then runs `client_auth = "optional"` and proves a CA-only
client and an mTLS client both fetch `/api/agents`, a foreign-CA client
certificate is rejected at the handshake, a wrong token without a certificate
still gets 401, and a CA-only snapshot succeeds, checking SIGTERM and orphan
cleanup throughout.
`scripts/onvif-e2e.sh` is the ONVIF gate: it starts the server with `[onvif]`
and `[media]` enabled, answers a python3 WS-Discovery probe, and proves
unauthenticated SOAP requests are rejected while authenticated `GetProfiles` /
`GetStreamUri` (HTTP Basic and WS-Security UsernameToken) return a stream whose
RTSP URL ffprobe reads as exactly one H.264 and one AAC.

## Verification

`scripts/verify-compression.sh` on 2026-11-28, `libvpx-vp9` CRF 42, 640×360,
60 frames at 1 fps:

| Control | Size |
|---|---:|
| static desktop (known-negative) | 2.8 KiB |
| per-frame noise (known-positive) | 3770.1 KiB |
| ratio | 1346.5× |

`--self-test 5`: 1280×720 synthetic capture at 1 fps produced a 2.9 KiB WebM,
`codec_name=vp9`.

## Limitations

- Archive is low-rate (default 1 fps): excellent for "was this watched", not for
  reading fine text in motion. Raise `capture_fps` at the cost of size.
- One keyframe per segment trades seeking granularity for size; seeking inside a
  10-minute segment decodes from its start.
- Wayland portal consent is per-session unless the screencast token is restored.
- Windows/macOS loopback audio requires a configured command.
- The archive is VP9 video + Opus audio in WebM. `encoder = "auto"` prefers
  `libvpx-vp9`; AV1/H.265/H.264 fallbacks exist for older ffmpeg builds.
- VP9 trades some compression efficiency versus AV1 for WebM-native playback
  and an all-royalty-free stack.
- Live view is JPEG/PCM; only the archive uses VP9/Opus.
- RTSP live egress and RTSP ANNOUNCE ingest both carry H.264 + AAC when the
  publisher sends audio (TCP-interleaved or UDP). An AAC access unit larger than
  8191 bytes cannot be represented in an RFC 3640 AAC-hbr packet and is dropped
  with a warning; AUs up to that size are fragmented to the MTU.
- HLS segment numbering and `#EXT-X-MEDIA-SEQUENCE` continue past the highest
  segment already on disk, so a publisher reconnect or server restart does not
  reuse a segment URI.
- The Home Assistant MQTT camera is still-image only; HLS/RTSP live cameras are
  not exposed through MQTT. The browser live view is WebSocket JPEG/PCM. The
  `[onvif]` device exposes live RTSP to ONVIF clients but no ONVIF events
  (motion, tamper), PTZ, analytics, or recording search.
- MQTT is plaintext unless `[mqtt].tls` is set (see `docs/mqtt-tls.md`); the
  control-plane `[tls]` block does not cover MQTT.
- The ONVIF device uses WS-Discovery UDP 3702 (fixed by the protocol) and its
  own SOAP HTTP port; both must be reachable from the client, and
  `public_base_url` should be set on a multi-homed host so probe replies
  advertise a reachable XAddr.
- RTSP stays plaintext unless `[media].rtsps_bind` is set, and `client_auth =
  "required"` blocks HLS/Home Assistant clients that lack a client certificate.
  Use `optional` — which accepts a certificate-less client but still rejects an
  invalid certificate — or terminate TLS for those consumers.
- RTSPS cannot be decoded by ffmpeg or Home Assistant (ffmpeg has no `rtsps`
  protocol); it is for VLC and other RTSP-over-TLS players.
- WHEP is video-only and optional (the `webrtc` build feature). It is validated
  against a str0m viewer, not a browser, and it has no STUN/TURN:
  `webrtc_bind_ip` must be directly reachable by the viewer, and the per-session
  UDP port is ephemeral. Treat it as LAN/VPN playback, not internet-facing NAT
  traversal.

GPL-3.0-or-later. See [LICENSE](LICENSE).
