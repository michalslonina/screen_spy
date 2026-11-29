# Encrypted live media: RTMPS and RTSPS

The live-media plane is plaintext by default (`rtmp://` ingest on 1935,
`rtsp://` egress on 8554) so existing publishers and ffmpeg/Home Assistant
consumers keep working. Two optional `[media]` keys add TLS listeners that reuse
the control plane's `[tls].cert`/`[tls].key`:

```toml
[tls]
cert = "/etc/screen-spy/server.crt"   # reused by the media TLS ports
key  = "/etc/screen-spy/server.key"

[media]
enabled = true
rtmp_bind = "0.0.0.0:1935"    # plaintext RTMP ingest (rtmp://)
rtsp_bind = "0.0.0.0:8554"    # plaintext RTSP egress (rtsp://)
rtmps_bind = "0.0.0.0:1936"   # optional TLS RTMP ingest (rtmps://)
rtsps_bind = "0.0.0.0:8322"   # optional TLS RTSP egress (rtsps://)
# public_rtmps_url = "rtmps://screen-spy.example.lan:1936"
```

## Which port serves which

| Key | Default | Scheme | Direction | Plaintext on this port |
|---|---|---|---|---|
| `rtmp_bind` | `0.0.0.0:1935` | `rtmp://` | ingest | yes (plaintext RTMP) |
| `rtsp_bind` | `0.0.0.0:8554` | `rtsp://` | egress + ANNOUNCE ingest | yes (plaintext RTSP) |
| `rtmps_bind` | unset | `rtmps://` | ingest | **refused** |
| `rtsps_bind` | unset | `rtsps://` | egress + ANNOUNCE ingest | **refused** |

The TLS listeners always attempt the TLS handshake first and never fall back to
plaintext, so a plaintext RTMP client pointed at the `rtmps_bind` port (or a
plaintext RTSP client pointed at `rtsps_bind`) is rejected by the handshake.
The plaintext `rtmp_bind`/`rtsp_bind` stay bound regardless, so firewall them
when only the encrypted ports should be reachable.

Media TLS is **server-auth only**: the server presents `[tls].cert`/`[tls].key`,
but no client certificate is requested (ffmpeg publishers and RTSP players do
not present one). `[tls].enabled` does not need to be set for media TLS to work;
the control plane can stay plain HTTP while the media plane runs TLS.

## Ingest (RTMPS)

When `rtmps_bind` is set, `screen_spy_media::publish_url` mints `rtmps://…`
instead of `rtmp://…`. Both the REST `POST /api/agents/{id}/media/start` and the
MQTT `media/start` button go through that one builder, so the scheme travels to
the agent automatically. Prefer `public_rtmps_url` for a reachable origin;
otherwise the host is derived from `rtmps_bind` (with the request `Host` for a
wildcard bind).

ffmpeg supports `rtmps://` natively (its `tls` protocol defaults to no
certificate verification, matching the self-signed/private-CA setups this
project uses), so the agent's ffmpeg publisher works unchanged. OBS also
publishes to `rtmps://` natively.

## Egress (RTSPS)

RTSPS is the same RTSP state machine over TLS:

```
rtsps://AGENT_ID:TOKEN@SERVER:<rtsps_port>/live/AGENT_ID
```

Authentication is identical to plaintext RTSP: a signed, agent-scoped playback
token as HTTP Basic password (username is the agent id), with `?token=TOKEN`
and the master server token (admin/back-compat) as fallbacks. The token is
checked on DESCRIBE, SETUP, and PLAY; an unauthenticated DESCRIBE is 401 with
the Basic challenge and no SDP.

### Clients

- **ffmpeg cannot play RTSPS**: `ffmpeg -protocols` lists `rtmps` but has no
  `rtsps` protocol. This means Home Assistant's Generic Camera and ONVIF
  integrations — both ffmpeg-based — cannot decode the RTSPS stream.
- The `rtsp_url` field returned by `GET /api/agents/{id}/media` and ONVIF
  `GetStreamUri` therefore stays plaintext `rtsp://` even when `rtsps_bind` is
  set, so ffmpeg consumers keep working. It carries the signed, agent-scoped
  playback token, never the master server token.
- Every viewer-facing URL follows that same rule: `hls_url` embeds the signed,
  agent-scoped playback token in its path (media players cannot send an
  `Authorization` header), `snapshot_url` and ONVIF `GetSnapshotUri` carry it
  as `?token=`, and `rtsp_url` embeds it as Basic userinfo. The HLS and
  snapshot routes reject the master token, a publish token, and another
  agent's playback token; only that agent's own playback token is accepted.
- VLC and other RTSP-over-TLS players can open the `rtsps://` URL above.

## Validation

A TLS bind without key material is a startup error, not a downgrade: if
`rtmps_bind`/`rtsps_bind` is set but `[tls].cert`/`[tls].key` are missing, the
server exits with a clear message.

`scripts/media-tls-e2e.sh` is the gate for this feature. It proves ffmpeg
publishes H.264/AAC over `rtmps://` (with HLS and plaintext RTSP egress still
carrying exactly one H.264 and one AAC), that plaintext RTMP/RTSP to the TLS
ports are refused, and that a scripted TLS client completes the RTSPS handshake
and DESCRIBE.
