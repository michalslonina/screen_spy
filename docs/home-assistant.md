# Home Assistant via MQTT

The server can bridge every connected agent into Home Assistant over MQTT
discovery. The bridge is server-side and off by default; the server and the
agents do not need the broker to run, and the bridge reconnects with backoff
when the broker is down.

MQTT gives Home Assistant the control plane (availability, capture settings,
snapshot, media start/stop) and a still-image camera. Live H.264/AAC is served
by the media plane over HLS and RTSP; see [Cameras](#cameras).

## Add-on (server on Home Assistant OS)

The Supervisor add-on runs `screen-spy-server` on the Home Assistant host. It
lives in its own repository, because Supervisor fetches add-on repositories
anonymously:

1. Settings → Add-ons → Add-on Store → ⋮ → Repositories, add
   `https://github.com/michalslonina/screen_spy-homeassistant-addon`.
2. Install **Screen Spy**.

This repository holds the image build (`home-assistant-addon/Dockerfile` and
`run.sh`); `.github/workflows/addon.yml` publishes
`ghcr.io/michalslonina/screen-spy-addon-{amd64,aarch64}`. The server is
compiled inside the add-on image, because the release binaries link against
Ubuntu 24.04's glibc (2.39) and the add-on base image is Debian 12 (2.36).

The image tag is the `version` in the add-on repository's
`screen_spy/config.yaml`; bump it there on every release. `addon.yml` fails the
tag build when the tag and that version disagree.

What the add-on does that a manual install does not:

- `host_network: true`, because RTMP 1935, RTSP 8554 and the per-session WHEP
  UDP sockets need real host ports (ephemeral UDP cannot be published).
- Reads `host`, `port`, `username` and `password` from the Supervisor's MQTT
  service (`services: [mqtt:want]`), so the Mosquitto credentials never appear
  in the add-on options. The broker name `core-mosquitto` is rewritten to
  `127.0.0.1`, because Supervisor names do not resolve in host network mode.
- Detects the LAN address (Supervisor default interface, then `hostname -I`)
  and uses it for the default `public_rtsp_url` / `public_rtmp_url` and the
  WHEP ICE candidate.
- Writes `/data/server.toml` and `/data/token` as `0600`; both survive add-on
  updates and are captured by Home Assistant snapshots. The token is never
  logged.
- Declares `hassio_api: true` (to ask the Supervisor which interface is the
  LAN one, so the default public URLs are right) and `homeassistant_api: true`
  (to reach Core at `http://supervisor/core/api/...` with
  `Authorization: Bearer $SUPERVISOR_TOKEN`; that proxy resolves only inside an
  add-on container). Both are *permissions*, so granting or removing one needs
  an add-on update with a new `version` in the add-on repository — a restart
  alone does not apply it.

Options map to the `[media]`/`[mqtt]` keys above: `token`, `http_port`,
`log_level`, `mqtt_enabled`, `snapshot_interval`, `media_enabled`,
`public_rtsp_url`, `public_rtmp_url`, `webrtc_enabled`, `webrtc_bind_ip`.

Agents then point at the Home Assistant host:

```sh
screen-spy-agent --server http://homeassistant.home.arpa:8787 --token <token>
```

The watchdog probes `http://127.0.0.1:8787/health`, so keep `http_port` at
`8787` or turn the watchdog off.

## Mosquitto

Minimal authenticated broker:

```conf
# /etc/mosquitto/conf.d/screen-spy.conf
listener 1883
allow_anonymous false
password_file /etc/mosquitto/passwd
```

```sh
sudo mosquitto_passwd -c /etc/mosquitto/passwd screen-spy
sudo systemctl restart mosquitto
```

Add the broker to Home Assistant under Settings → Devices & Services → MQTT
(broker host, port, and the credentials above). Keep the broker on the same
trusted LAN or VPN as the server. The bridge speaks plain MQTT by default; set
`[mqtt].tls = true` for `mqtts://` (see [mqtt-tls.md](mqtt-tls.md)).

TLS listener with a private CA:

```conf
# /etc/mosquitto/conf.d/screen-spy-tls.conf
listener 8883
allow_anonymous false
password_file /etc/mosquitto/passwd
cafile   /etc/mosquitto/ca.crt
certfile /etc/mosquitto/server.crt
keyfile  /etc/mosquitto/server.key
```

mTLS (broker requires a client certificate):

```conf
listener 8884
allow_anonymous false
password_file /etc/mosquitto/passwd
cafile      /etc/mosquitto/ca.crt
certfile    /etc/mosquitto/server.crt
keyfile     /etc/mosquitto/server.key
require_certificate true
```

Matching `[mqtt]` keys are in [mqtt-tls.md](mqtt-tls.md); the broker
certificate must carry `[mqtt].host` as a SAN (IP SAN for an IP literal).

## Server configuration

`/etc/screen-spy/server.toml` (or `~/.config/screen-spy/server.toml`):

```toml
[mqtt]
enabled = true
host = "192.168.0.10"
port = 1883
username = "screen-spy"
password = "..."
client_id = "screen-spy-server"
discovery_prefix = "homeassistant"
base_topic = "screen-spy"
snapshot_interval_secs = 0
tls = false
# ca_file = "/etc/screen-spy/mqtt-ca.crt"          # verify the broker; replaces system roots
# client_cert = "/etc/screen-spy/mqtt-client.crt"  # optional mTLS
# client_key = "/etc/screen-spy/mqtt-client.key"
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Start the bridge |
| `host` / `port` | `127.0.0.1` / `1883` | Broker address |
| `username` / `password` | empty | Broker credentials; empty means anonymous |
| `client_id` | `screen-spy-server` | MQTT client id |
| `discovery_prefix` | `homeassistant` | Home Assistant discovery prefix |
| `base_topic` | `screen-spy` | Root for agent topics |
| `snapshot_interval_secs` | `0` | Periodic still interval; `0` disables automatic stills |
| `tls` | `false` | Connect over `mqtts://`; `false` keeps plaintext MQTT |
| `ca_file` | unset | Private CA (PEM) that verifies the broker; replaces the system trust store |
| `client_cert` / `client_key` | unset | Client certificate + key for brokers that require mTLS |

The server logs only the broker host, port, and discovery prefix — never the
username, password, client key, or server token.

Topics per agent, with `base = <base_topic>/<agent_id>`:

| Topic | Direction | Retained | Payload |
|---|---|---|---|
| `<base>/availability` | bridge → broker | yes | `online` / `offline` |
| `<base>/state` | bridge → broker | yes | Agent status JSON |
| `<base>/snapshot` | bridge → broker | no | JPEG still |
| `<base>/snapshot` | broker → bridge | — | `PRESS` / empty: take a still |
| `<base>/set/paused` | broker → bridge | — | `ON` / `OFF` |
| `<base>/set/capture_fps` | broker → bridge | — | number |
| `<base>/set/crf` | broker → bridge | — | integer |
| `<base>/set/width` | broker → bridge | — | integer |
| `<base>/set/retention_days` | broker → bridge | — | integer |
| `<base>/set/retention_max_bytes` | broker → bridge | — | integer |
| `<base>/live/start` | broker → bridge | — | `PRESS` / empty |
| `<base>/live/stop` | broker → bridge | — | `PRESS` / empty |
| `<base>/media/start` | broker → bridge | — | `PRESS` / empty: start the RTMP publisher |
| `<base>/media/stop` | broker → bridge | — | `PRESS` / empty: stop it |
| `<base>/command_result` | bridge → broker | no | Result JSON |

Discovery is retained per entity at
`<discovery_prefix>/<component>/<unique_id>/config`. All entity documents set
`qos = 0`, a shared `device` block, and an `origin` block
(`name = "screen-spy"`, `sw_version`).

## Devices and identity

Each agent is one Home Assistant device:

- Device identifier: `screen_spy_<agent_id>`
- Display name: `Screen Spy <display_name>`
- Manufacturer: `screen-spy`
- Model: `Screen Spy Agent`
- `sw_version`: the agent's own version

`agent_id` is the stable key. `display_name` is only the human label and falls
back to the agent hostname (server side) or the agent id. For Weronika and
Benjamin, give each machine a distinct `agent_id` and a friendly
`display_name` in that machine's `agent.toml`:

```toml
# Weronika's T570
agent_id = "weronika-t570"
display_name = "Weronika"
```

```toml
# Benjamin's X260
agent_id = "benjamin-x260"
display_name = "Benjamin"
```

That yields two separate devices, `Screen Spy Weronika` and
`Screen Spy Benjamin`, with topics such as
`screen-spy/weronika-t570/state` and `screen-spy/benjamin-x260/set/paused`.
Changing `display_name` renames the device in Home Assistant; changing
`agent_id` creates a new device.

### Capture needs an X11 session on GNOME

The agent grabs frames with `xcap`, which on Linux goes through X11. On a
**Wayland** GNOME session there is no usable path:

- The Wayland/monitor paths land in `org.gnome.Shell.Screenshot` or the
  Screenshot portal, which asks a human at the machine to approve *every*
  grab. The capture thread blocks on the dialog, so the tile shows nothing
  while a prompt the child never sees is waiting.
- Xwayland is not a fallback: it only contains X11 clients, so a grab of it is
  a blank (or wallpaper-only) screen.

So a GNOME host must be logged into an **Xorg** session (`WaylandEnable=false`
in `/etc/gdm3/custom.conf`, or "GNOME on Xorg" / "Pop on Xorg" picked at the
login screen, which GDM then remembers). Verify with
`echo $XDG_SESSION_TYPE` — `x11` works, `wayland` does not. Monitor
enumeration always goes through xcb/randr even on Wayland, so `--list-monitors`
also needs `DISPLAY` and `XAUTHORITY` set; a missing one shows up as
`Connection closed, error during parsing display string`.

### Framebuffer capture (`fbgrab`)

Set `capture_backend = "fbgrab"` to read the kernel framebuffer directly
instead of driving X11 or the portal. `fb_device` selects the device (default
`/dev/fb0`); the agent needs read access, i.e. membership in `video`. This path
needs no display server and shows no consent dialog, but it can only see what
the kernel's fbdev layer holds: a compositor that renders straight through KMS
does not mirror its scanout to `/dev/fbN`, and the buffer can then be stale or
black. Check on the target with `--list-monitors` (it reports the framebuffer
geometry) and watch the agent logs — it warns when frames stay all black.

### KMS scanout capture (`kmsgrab`)

Set `capture_backend = "kmsgrab"` to read the DRM scanout buffer directly.
`drm_device` selects the card (default: the first `/dev/dri/cardN` with an
active scanout). No display server, no portal, no consent dialog. One kernel
requirement:

- Exporting the buffer needs `CAP_SYS_ADMIN`, so the agent must run as root —
  a **system** unit, not a user unit. Unprivileged, `--list-monitors` still
  reports the geometry, format and modifier, but every capture fails with the
  `CAP_SYS_ADMIN` message.

Intel, AMD and NVIDIA compositors normally scan out a tiled buffer, which no
CPU read turns back into a picture. The scanout dmabuf is then imported into
EGL (`EGL_EXT_image_dma_buf_import` + `_modifiers`, with the modifier so the
driver detiles it) and blitted through the GPU into a linear RGBA buffer. This
needs a working EGL/GL driver for the card; it does not need a session or a
`WAYLAND_DISPLAY`. A linear scanout skips GL entirely and is read straight
from the mapping. `kmsgrab_detile = false` disables the GPU path, and a tiled
scanout then fails with its modifier named (e.g. `0x3000000004fe014`) instead
of a scrambled image.

A systemd **user** unit should force the X11 environment regardless of what
the session exports, because a stale `WAYLAND_DISPLAY` silently selects the
blocked path:

```ini
Environment=DISPLAY=:0
Environment=XAUTHORITY=%h/.Xauthority
ExecStart=/usr/bin/env -u WAYLAND_DISPLAY -u XDG_SESSION_TYPE \
  %h/.local/bin/screen-spy-agent --config %h/.config/screen-spy/agent.toml
```

## Entities

For each agent, `unique_id = screen_spy_<agent_id>_<suffix>`. The state topic
is `<base>/state` unless noted.

| Entity | Type | Suffix | Reads / writes |
|---|---|---|---|
| Online | `binary_sensor` | `online` | `online` / `offline` from `<base>/availability`; `device_class: connectivity` |
| Paused | `switch` | `paused` | `paused` from state JSON; command `set/paused` with `ON` / `OFF` |
| Capture FPS | `number` | `capture_fps` | `capture_fps`; command `set/capture_fps`; range 0.2–5.0, step 0.1 |
| CRF | `number` | `crf` | `crf`; command `set/crf`; range 10–63, step 1 |
| Capture Width | `number` | `width` | `width`; command `set/width`; range 320–3840, step 2 |
| Effective FPS | `sensor` | `effective_fps` | `effective_fps` |
| Segments | `sensor` | `segments_total` | `segments_total`; `total_increasing` |
| Storage | `sensor` | `storage_bytes` | `storage_bytes` in bytes; `total_increasing` |
| Current Segment | `sensor` | `current_segment` | `current_segment`, or `none` |
| Last Error | `sensor` | `last_error` | `last_error`, or `none` |
| Snapshot | `button` | `snapshot` | Press publishes a still to `<base>/snapshot` |
| Start Live | `button` | `live_start` | Sends `Command::StartLive` defaults |
| Stop Live | `button` | `live_stop` | Sends `Command::StopLive` |
| Start Media | `button` | `media_start` | Publishes `PRESS` to `<base>/media/start` |
| Stop Media | `button` | `media_stop` | Publishes `PRESS` to `<base>/media/stop` |
| Media Active | `binary_sensor` | `media_active` | `media.active` from state JSON; `device_class: running` |
| Media FPS | `sensor` | `media_fps` | `media.fps` |
| Media Bitrate | `sensor` | `media_bitrate_kbps` | `media.bitrate_kbps` in kbit/s |
| Camera | `camera` | `camera` | `image_topic` = `<base>/snapshot`; availability topic |

The state JSON is the full `AgentStatus`: `paused`, `capture_fps`,
`effective_fps`, `crf`, `width`, `current_segment`, `segments_total`,
`storage_bytes`, `last_error`, `live`, `media`, and the rest. Retained discovery
and state let Home Assistant recover the device after a restart.

Commands sent by Home Assistant are validated by the bridge. Numeric payloads
must parse; bad values produce a non-retained result on
`<base>/command_result` with `{"ok": false, "agent_id": ..., "error": ...}` and
are not forwarded. Accepted out-of-range values are clamped by the agent's
config normalizer. Successful commands return
`{"ok": true, "agent_id": ..., "command": ..., "data": ...}`. A media start is
the one command whose `publish_url` is sensitive; the bridge replaces that
field with `"[redacted]"` in every `command_result`.

The bridge republishes all discovery and state when it connects to the broker
and when Home Assistant publishes `online` to
`<discovery_prefix>/status`. It marks an agent `offline` as soon as that agent
disconnects from the server, and marks every connected agent `offline` on a
clean server shutdown while the broker link is still up.

## Live media

Start Media sends `Command::StartMedia` with the REST defaults: 10 fps, max
width 1280, 2500 kbit/s, audio on. The server mints the tokenized RTMP publish
URL from its media plane and sends it to the agent over the authenticated
WebSocket; it never appears in discovery, state, availability, or
`command_result`.

A start is refused with a clear `command_result` error when `[media]` is
disabled, or when `public_rtmp_url` is unset while `rtmp_bind` is a wildcard
address (the bridge has no HTTP `Host` header, so a derived loopback URL would
not reach a remote agent). Stop Media sends `Command::StopMedia`.

The `media_active`, `media_fps`, and `media_bitrate_kbps` entities read the
`media` object of state JSON, which is absent or `null` when the agent does not
report media status. Live output is idle until Start Media is pressed.

## Cameras

The MQTT camera is a still-image camera. The bridge publishes JPEGs to
`<base>/snapshot` (non-retained, so subscribers get the next frame) on two
occasions:

- the Snapshot button is pressed (on demand), and
- every `snapshot_interval_secs` when that setting is greater than zero.

Periodic stills run outside the MQTT event loop with a 5 s command wait and an
8 s hard timeout per agent, so one slow or offline agent cannot stall the
bridge. With the default `snapshot_interval_secs = 0`, the camera only updates
when the Snapshot button is pressed.

Full-motion live view in the screen-spy web UI uses WebSocket JPEG/PCM and is
not exposed over MQTT. For live H.264 in Home Assistant, add a Generic Camera
fed by the media plane.

### Generic Camera

Live output is idle until Start Media is pressed; the camera errors until then.
The stream key is `live/<agent_id>`.

RTSP (H.264 + AAC when the agent's publisher sends audio). Playback is checked
on DESCRIBE, SETUP, and PLAY (an unauthenticated DESCRIBE is 401 with no SDP).
The server returns a signed, agent-scoped RTSP URL — copy it from
`GET /api/agents/{id}/media` (`rtsp_url`) or ONVIF `GetStreamUri` into the
Generic Camera stream source. By default
(`[media].playback_token_ttl_secs = 0`) that signed token never expires, so the
config keeps working until the server token is rotated; a positive TTL expires
it and you must re-copy the URL. The master server token still works as an
admin/back-compat Basic-auth password (username = agent id):

| Field | Value |
|---|---|
| Stream source | the `rtsp_url` from `GET /api/agents/{id}/media` (or `rtsp://<server>:8554/live/<agent_id>`) |
| Username | `<agent_id>` (ignored when the stream source already carries `user:pass@`) |
| Password | `<server-token>` only for the admin/back-compat path; prefer the signed URL |
| Still image URL | the `snapshot_url` from `GET /api/agents/{id}/media` (or `http://<server>:8787/api/agents/<agent_id>/snapshot?token=<playback-token>`) |

HLS (H.264 + AAC), with the agent's signed, scoped playback token in the path:

`http://<server>:8787/media/hls/<agent_id>/<playback-token>/index.m3u8`

HLS, snapshot, and RTSP URLs returned by the server all embed the signed,
agent-scoped playback token instead of the server token, so a viewer with one
agent's URL cannot read another agent; the master token is never placed in a
viewer-facing URL. A player that cannot send Basic auth can use the RTSP query
fallback instead: `rtsp://<server>:8554/live/<agent_id>?token=<server-token>`
(the admin/back-compat master token, still accepted on the RTSP gate only).
Prefer RTSP on the trusted LAN. Audio is available over HLS and RTSP (AAC), and
in the screen-spy web UI.

### TLS

With `[tls].enabled = true`, change the still and HLS URLs from `http://` to
`https://`; the agent's `server_url` becomes `wss://`. RTSP stays plaintext and
still requires Basic auth (or `?token=`); only the control plane and HLS use
TLS.

Home Assistant cannot use the media plane's RTSPS listener (`[media].rtsps_bind`):
its Generic Camera and ONVIF integrations both decode with ffmpeg, which has no
`rtsps` protocol. Keep `rtsp_bind` reachable for Home Assistant; RTSPS is for
VLC and other RTSP-over-TLS players (see [media-tls.md](media-tls.md)).

Generic Camera's **Verify SSL certificate** option only understands the public
trust store. For a private CA, either import `ca.crt` into the Home Assistant
container's trust store (for example
`/usr/local/share/ca-certificates/screen-spy.crt` followed by
`update-ca-certificates`) and leave verification on, or turn verification off
for that camera. Prefer importing the CA; the HLS URL contains the bearer token.

Home Assistant's Generic Camera and HLS player cannot present a client
certificate. When the server sets `client_auth = "required"`, their requests are
rejected at the TLS handshake. Use `client_auth = "none"` (CA alone verifies the
server) or `"optional"` for HA-facing servers, or put a TLS-terminating proxy in
front that supplies the client identity. `optional` accepts the certificate-less
HA client, but a client that presents an invalid certificate (e.g. a foreign CA)
is still rejected at the handshake.

### Manual Home Assistant checklist

1. Set `[mqtt]` (`enabled = true`, broker credentials) and `[media]`
   (`enabled = true`, `public_rtmp_url`); restart the server.
2. Settings → Devices & Services → MQTT shows the agent device with Online,
   Start Media, Stop Media, Media Active, Media FPS, Media Bitrate, and Camera.
3. Press Start Media: Media Active turns on, and the Generic Camera starts
   playing from the RTSP or HLS URL. The Snapshot button refreshes the still.
4. Press Stop Media: Media Active turns off and the stream ends.

## Security

- Run the MQTT broker on a trusted LAN or VPN. The bridge uses plain MQTT by
  default; set `[mqtt].tls = true` (and `ca_file` for a private CA) so the
  password and payloads are encrypted, or use a VPN/TLS-terminating broker.
- The screen-spy bearer token stays in the agent and server configs. The MQTT
  username/password stay in `server.toml`; neither appears in discovery, state,
  or logs (the bridge never logs the password, client key, or token).
- Media publish tokens are minted per start and sent only to the agent over the
  authenticated WebSocket. `command_result` never echoes the token or the
  publish URL.
- Anyone who can publish to the broker can pause capture, change quality,
  request screenshots, and start/stop live view. Use Mosquitto ACLs so only the
  server and Home Assistant can publish to `screen-spy/#`.
- Discovery and availability are retained. After decommissioning an agent or
  the server, clear its retained topics, for example
  `mosquitto_pub -r -n -t 'homeassistant/binary_sensor/screen_spy_<agent_id>_online/config'`
  and the other retained discovery, state, and availability topics.
- Snapshot JPEGs contain whatever is on screen and are published unencrypted
  unless MQTT TLS is enabled. Treat broker access as equivalent to screen
  visibility.
- `[tls]` covers the control plane and HLS, not MQTT or RTSP; MQTT TLS is a
  separate `[mqtt].tls` switch (see [mqtt-tls.md](mqtt-tls.md)). Control-plane
  `client_auth = "required"` is incompatible with HA's Generic Camera/HLS
  player, which cannot send a client certificate; use `none`/`optional` or
  terminate TLS elsewhere. `optional` accepts the certificate-less HA client
  but still rejects an invalid certificate.
