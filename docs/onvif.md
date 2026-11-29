# ONVIF Profile S

The server can present itself as a discoverable ONVIF Profile S camera so Home
Assistant's ONVIF integration and ONVIF-compatible NVRs find and play the live
stream without the MQTT bridge. Off by default; enable `[onvif]` and `[media]`.

One ONVIF **device** represents the whole server. Each connected agent is one
**profile** whose token is the agent id, so the ONVIF credential is the RTSP
pair: username is the agent id, password is the server token. The token is
never logged. `GetStreamUri` returns the media plane's RTSP URL, whose Basic
userinfo carries a signed, agent-scoped playback token rather than the server
token; `GetSnapshotUri` returns the control-plane snapshot endpoint with the
same signed, agent-scoped playback token in the `?token=` query (the same URL
forms the media plane already emits).

## Configuration

```toml
[onvif]
enabled = true
bind = "0.0.0.0:8080"                 # Device + Media SOAP HTTP listener
public_base_url = "http://screen-spy.lan:8080"   # XAddr advertised via WS-Discovery
```

| Key | Default | Meaning |
|---|---|---|
| `enabled` | `false` | Start the ONVIF device |
| `bind` | `0.0.0.0:8080` | HTTP listener for the SOAP services |
| `public_base_url` | unset | Origin advertised as the XAddr; derived from `bind` when it names a specific address, and **required** when `bind` is a wildcard (`0.0.0.0`/`[::]`) |

A wildcard `bind` with no `public_base_url` is a startup error: probe replies
would otherwise advertise an unreachable `127.0.0.1`. WS-Discovery always uses
UDP port 3702 (the protocol's well-known port), joined to the 239.255.255.250
group on the default interface. On a multi-homed box set `public_base_url` so
probe replies advertise a reachable address. Firewall the ONVIF port and 3702
to the trusted LAN/VPN, the same as the media plane ports.

## Discovery

On start the device multicasts a WS-Discovery `Hello`; on stop a `Bye`. A
`Probe` for `dn:NetworkVideoTransmitter` is answered with a `ProbeMatches`
carrying:

- `Types`: `dn:NetworkVideoTransmitter`
- `Scopes`: `onvif://www.onvif.org/type/video_encoder`,
  `onvif://www.onvif.org/type/audio_encoder`,
  `onvif://www.onvif.org/Profile/Streaming`, `onvif://www.onvif.org/Profile/S`,
  a `name` scope and a `hardware` scope
- `XAddrs`: `<public_base_url>/onvif/device_service`

`ONVIF Device Manager`, `onvif-zeep`, and Home Assistant's discovery all use
the WS-Discovery 2005/04 namespace and action URIs this server speaks.

## Services

SOAP 1.2, POST, on `<base>/onvif/device_service` and
`<base>/onvif/media_service`.

Device service: `GetSystemDateAndTime`, `GetDeviceInformation`,
`GetCapabilities`, `GetServices`, `GetScopes`.

Media service: `GetProfiles`, `GetVideoSources`,
`GetVideoSourceConfigurations`, `GetVideoEncoderConfigurations`,
`GetServiceCapabilities`, `GetStreamUri`, `GetSnapshotUri`.

`GetStreamUri` returns the media plane's RTSP URL for the requested profile
token (a signed, agent-scoped playback token embedded as Basic userinfo,
exactly as `rtsp_url()` builds it):
`rtsp://<agent>:<token>@<server>:8554/live/<agent>`. The RTSP playback
gate checks that token on DESCRIBE, SETUP, and PLAY (an unauthenticated
DESCRIBE is 401 with no SDP); the master server token is not embedded and
still works as an admin/back-compat credential. The URL stays plaintext
`rtsp://` even when `[media].rtsps_bind` is set, because Home Assistant's ONVIF
integration decodes with ffmpeg, which has no `rtsps` protocol; see
[docs/media-tls.md](media-tls.md). `GetSnapshotUri`
returns the control-plane snapshot endpoint with the agent's signed, scoped
playback token in the query (never the master token):
`http://<server>:8787/api/agents/<agent>/snapshot?token=<playback-token>`.
That snapshot endpoint accepts the scoped playback token in `?token=`; the
master server token is rejected there (the admin CLI path presents it as
`Authorization: Bearer` instead). An unknown profile token is a SOAP fault
(`ter:InvalidArgVal`), as is an unsupported operation
(`ter:ActionNotSupported`).

## Authentication

Every SOAP request must authenticate except `GetSystemDateAndTime`, the ONVIF
time-sync bootstrap: onvif-zeep's `adjust_time` path calls it before it has a
clock-adjusted digest. The accepted schemes are:

- **WS-Security UsernameToken** with `PasswordDigest` (what Home Assistant's
  `onvif-zeep` client signs by default — `encrypt=True`) or `PasswordText`.
- **HTTP Basic** (`Authorization: Basic`), the RTSP credential pair.
- **HTTP Digest** (MD5, `qop=auth`) for NVRs that prefer it.

The password is always the server token (constant-time compared); the username
is the agent id. Requests without credentials are rejected with HTTP 401 and a
SOAP fault; the Digest/Basic challenge is returned on that 401.

## Home Assistant

Settings → Devices & Services → ONVIF: enter the server's `public_base_url`
host, port 8080 (or whatever `bind` uses), username `<agent_id>`, password
`<server-token>`. The integration calls `GetDeviceInformation`, `GetCapabilities`
(finding the Media XAddr), `GetProfiles`, then `GetStreamUri` to play the RTSP
stream. Press Start Media on the agent (MQTT or the REST/media button) first:
the stream is idle until the agent's publisher runs.

Snapshot needs `[media].public_base_url` set so `GetSnapshotUri` returns an
absolute URL; without it the URL is relative to the control plane.

## Not implemented

- Eventing / `PullPointSubscription` (motion, tamper, etc.) — Home Assistant
  adds these entities only when the device exposes events.
- PTZ, analytics, recording search, replay, and imaging services.
- ONVIF *streaming* (RTP/RTSP URI variants other than the media plane's RTSP)
  — `GetStreamUri` always returns the RTSP egress URL.
- Digest/MD5 is the RFC 2617 algorithm; NVRs that require the newer
  `algorithm=SHA-256` (RFC 7616) are not supported.
