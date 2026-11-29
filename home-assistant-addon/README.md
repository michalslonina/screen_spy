# Screen Spy

Runs the Screen Spy control server on Home Assistant OS. Agents on the
monitored machines connect in; this add-on serves the web UI, agent status,
snapshots and the media plane (HLS, RTSP, optional WebRTC).

The MQTT bridge is wired to the Supervisor: when the Mosquitto add-on is
installed, each agent appears as a Home Assistant device automatically. No
broker credentials need to be copied into the options.

## Installation

1. Settings → Add-ons → Add-on Store → ⋮ → Repositories.
2. Add `https://github.com/michalslonina/screen_spy`.
3. Install **Screen Spy** and start it.

If the repository is private, Supervisor cannot fetch it anonymously. In that
case copy this folder to `/addons/screen_spy/` on the Home Assistant host
(Samba or SSH add-on) and install it as a local add-on. The images referenced
by `config.yaml` must also be public: Packages → `screen-spy-addon-amd64` /
`screen-spy-addon-aarch64` → Package settings → Public.

The add-on uses host networking: it binds 8787 (HTTP), 1935 (RTMP) and 8554
(RTSP) directly on the Home Assistant host. Do not publish those ports to the
internet.

Images are published by `.github/workflows/addon.yml` when a `v*` tag matches
the `version` in `config.yaml`, or on a manual run with `push` checked. Bump
`version` in `config.yaml` for every release; Supervisor only reinstalls when
the version changes.

## Options

| Option | Default | Meaning |
| --- | --- | --- |
| `token` | generated | Master token. Left empty, one is generated on first start and stored in `/data/token`. |
| `http_port` | `8787` | Control server port. |
| `log_level` | `info` | `trace`, `debug`, `info`, `warn` or `error`. |
| `mqtt_enabled` | `true` | Publish Home Assistant discovery and state. |
| `snapshot_interval` | `0` | Seconds between stills published to the camera entity; `0` disables them. |
| `media_enabled` | `true` | Bind RTMP/RTSP and serve HLS. |
| `public_rtsp_url` | detected | RTSP origin used in discovery; defaults to `rtsp://<lan-ip>:8554`. |
| `public_rtmp_url` | detected | RTMP origin shown to agents; defaults to `rtmp://<lan-ip>:1935`. |
| `webrtc_enabled` | `false` | WHEP (WebRTC) playback. |
| `webrtc_bind_ip` | detected | Address WHEP advertises; required if detection fails. |

## Reading the token

The simplest path is to set `token` yourself (`openssl rand -hex 32`) in the
add-on configuration. With `token` left empty, one is generated on first start
and stored inside the container at `/data/token`:

- SSH add-on (Protection mode off): `docker exec addon_<slug> cat /data/token`,
  where `<slug>` is shown in the add-on's URL bar.

`/data/token` and `/data/server.toml` are mode 0600; the token is never written
to the log. Back up `/data` with the add-on snapshot.

## Connecting agents

On each monitored machine, run the agent with the server URL and the token:

```sh
screen-spy-agent --server http://homeassistant.home.arpa:8787 --token <token>
```

Media publishing uses a signed token minted by the server
(`screen-spy-server --mint-media-token <agent-id>`); see the main README.

## Home Assistant entities

With the Mosquitto add-on installed, the add-on creates one device per agent:
availability, capture settings, snapshot and media start/stop buttons, sensors,
and a still-image camera. Live H.264/AAC is available as a Generic Camera using
the RTSP URL shown in the agent's `rtsp_url` attribute.

## WebRTC

`webrtc_enabled` serves WHEP at `/media/whep/{agent}/{token}` for viewers on the
same LAN or VPN. Sessions use ephemeral UDP ports, which is why the add-on runs
with host networking. There is no STUN/TURN support; do not enable it for remote
viewing.
