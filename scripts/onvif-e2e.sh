#!/usr/bin/env bash
# End-to-end gate for the ONVIF Profile S device (phase 12).
#
# A synthetic agent publishes H.264/AAC over RTMP, and the gate proves the
# ONVIF device is discoverable and playable:
#   * WS-Discovery Probe (python3, unicast to 127.0.0.1:3702) returns a
#     ProbeMatch advertising NetworkVideoTransmitter and the device XAddr
#   * an unauthenticated SOAP request is rejected (HTTP 401)
#   * authenticated GetProfiles (HTTP Basic) lists the agent profile
#   * authenticated GetStreamUri (WS-Security UsernameToken PasswordDigest,
#     what Home Assistant's onvif-zeep sends) returns an RTSP URL that
#     ffprobe reads as exactly one H.264 and one AAC
#   * both processes exit 0 on SIGTERM and leave no publisher behind
#
# Self-testing controls: a known-positive ffmpeg sample ffprobe must see as
# h264+aac, and a known-negative ffprobe on a missing file must fail. A broken
# harness aborts loudly and never prints PASS.
#
# Full output is appended to ~/.cache/larg-logs/$(date +%F).log. The release
# build runs under ~/.local/bin/mnice. The server token never reaches the log.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = environment/control/build failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVER_BIN="$ROOT/target/release/screen-spy-server"
AGENT_BIN="$ROOT/target/release/screen-spy-agent"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-onvif-e2e.XXXXXX)
SERVER_CFG="$TMP/server.toml"
AGENT_CFG="$TMP/agent.toml"
HLS_DIR="$TMP/hls"
AGENT_DATA="$TMP/agent-data"
POS_MP4="$TMP/positive.mp4"
SERVER_LOG="$TMP/server.out"
AGENT_LOG="$TMP/agent.out"
GET_PROFILES="$TMP/get-profiles.xml"
GET_TIME="$TMP/get-system-date-and-time.xml"
GET_TIME_RESP="$TMP/get-system-date-and-time-resp.xml"
GET_STREAM_URI="$TMP/get-stream-uri.xml"
STREAM_URI_RESP="$TMP/stream-uri-resp.xml"

SERVER_PID=""
AGENT_PID=""
GATE_FAIL=0

declare -a ORDER=()
declare -A RESULT=()
declare -A DETAIL=()

record() {
  local name=$1 status=$2 detail=${3:-}
  ORDER+=("$name")
  RESULT["$name"]=$status
  DETAIL["$name"]=$detail
  [ "$status" = PASS ] || GATE_FAIL=1
}

record_info() {
  local name=$1 status=$2 detail=${3:-}
  ORDER+=("$name")
  RESULT["$name"]=$status
  DETAIL["$name"]=$detail
}

finish() {
  echo
  echo "screen-spy onvif e2e gate"
  echo "log: $LOG"
  printf '%-30s %-10s %s\n' "ITEM" "RESULT" "DETAIL"
  printf '%-30s %-10s %s\n' "----" "------" "------"
  local key
  for key in "${ORDER[@]}"; do
    printf '%-30s %-10s %s\n' "$key" "${RESULT[$key]:-MISSING}" "${DETAIL[$key]:-}"
  done
  echo
  if [ "$GATE_FAIL" -ne 0 ]; then
    echo "GATE: FAIL"
    exit 1
  fi
  echo "GATE: PASS"
  exit 0
}

abort_control() {
  echo
  echo "CONTROL FAILURE: $*" >&2
  echo "=== $(date -Is) CONTROL FAILURE: $*" >>"$LOG"
  echo "Harness is not trustworthy; refusing to run the gate." >&2
  exit 3
}

cleanup() {
  set +e
  [ -n "$AGENT_PID" ] && kill -TERM "$AGENT_PID" 2>/dev/null
  [ -n "$SERVER_PID" ] && kill -TERM "$SERVER_PID" 2>/dev/null
  sleep 0.2
  [ -n "$AGENT_PID" ] && kill -KILL "$AGENT_PID" 2>/dev/null
  [ -n "$SERVER_PID" ] && kill -KILL "$SERVER_PID" 2>/dev/null
}
trap cleanup EXIT

log_cmd() {
  local desc=$1
  shift
  printf '=== %s :: %s ::' "$(date -Is)" "$desc" >>"$LOG"
  printf ' %q' "$@" >>"$LOG"
  printf '\n' >>"$LOG"
  "$@" >>"$LOG" 2>&1
  local rc=$?
  printf '=== exit %d :: %s\n' "$rc" "$desc" >>"$LOG"
  return "$rc"
}

CAPTURE_OUT=""
capture() {
  local desc=$1
  shift
  printf '=== %s :: %s\n' "$(date -Is)" "$desc" >>"$LOG"
  CAPTURE_OUT=$("$@" 2>>"$LOG")
  local rc=$?
  printf '%s\n' "$CAPTURE_OUT" >>"$LOG"
  printf '=== exit %d :: %s\n' "$rc" "$desc" >>"$LOG"
  return "$rc"
}

wait_port() {
  local host=$1 port=$2 tries=$3 i=0
  while [ "$i" -lt "$tries" ]; do
    if (exec 3<>"/dev/tcp/$host/$port") 2>/dev/null; then
      exec 3>&- 3<&- 2>/dev/null
      return 0
    fi
    sleep 0.1
    i=$((i + 1))
  done
  return 1
}

# wait_hls <dir> <min_segments> <tries_250ms>
wait_hls() {
  local dir=$1 min=$2 tries=$3 i=0 n
  while [ "$i" -lt "$tries" ]; do
    if [ -f "$dir/index.m3u8" ]; then
      n=$(find "$dir" -maxdepth 1 -type f -name 'seg*.ts' 2>/dev/null | wc -l)
      [ "$n" -ge "$min" ] && return 0
    fi
    sleep 0.25
    i=$((i + 1))
  done
  return 1
}

codecs_of_json() {
  printf '%s' "$1" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    print("parse-error")
    sys.exit(0)
print(" ".join("%s:%s" % (s.get("codec_type", ""), s.get("codec_name", ""))
               for s in d.get("streams", [])))
'
}

json_field() {
  printf '%s' "$1" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    print("parse-error"); sys.exit(0)
path = sys.argv[1].split(".")
for key in path:
    if isinstance(d, dict):
        d = d.get(key)
    else:
        d = None
        break
if isinstance(d, bool):
    print("true" if d else "false")
elif d is None:
    print("null")
else:
    print(d)
' "$2"
}

pick_port() {
  python3 -c 'import socket
s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

stop_pid() {
  local p=$1 i=0
  [ -z "$p" ] && return 0
  if kill -0 "$p" 2>/dev/null; then
    kill -TERM "$p" 2>/dev/null
    while [ "$i" -lt 30 ]; do
      kill -0 "$p" 2>/dev/null || break
      sleep 0.1
      i=$((i + 1))
    done
    kill -KILL "$p" 2>/dev/null
  fi
  wait "$p" 2>/dev/null
  return 0
}

agent_online() {
  local body
  body=$(curl -s "http://127.0.0.1:$HTTP_PORT/api/agents?token=$SECRET") || return 1
  printf '%s' "$body" | AGENT="$AGENT" python3 -c '
import json, sys, os
try:
    agents = json.load(sys.stdin)
except Exception:
    sys.exit(1)
print("yes" if any(a.get("agent_id") == os.environ["AGENT"] for a in agents) else "no")
' | grep -qx yes
}

# ─────────────────────────── environment / controls ─────────────────────────

for tool in ffmpeg ffprobe curl python3 pgrep; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "$tool not found; cannot run the gate" >&2
    exit 2
  }
done
[ -x "$MNICE" ] || {
  echo "mnice not found at $MNICE; long builds must run under mnice" >&2
  exit 2
}

capture "control: generate known-positive H.264/AAC sample" \
  ffmpeg -hide_banner -loglevel error -y \
  -f lavfi -i "testsrc2=size=160x120:rate=10" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" \
  -t 3 -c:v libx264 -preset ultrafast -g 20 -pix_fmt yuv420p \
  -c:a aac -f mp4 "$POS_MP4" \
  || abort_control "ffmpeg could not generate the H.264/AAC sample"

capture "control: ffprobe known-positive" \
  ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$POS_MP4" \
  || abort_control "ffprobe failed on a file it must read"
POS_CODECS=$CAPTURE_OUT
printf '%s\n' "$POS_CODECS" | grep -qx h264 \
  || abort_control "known-positive sample has no h264: [$POS_CODECS]"
printf '%s\n' "$POS_CODECS" | grep -qx aac \
  || abort_control "known-positive sample has no aac: [$POS_CODECS]"
record control-positive PASS "h264+aac"

capture "control: ffprobe known-negative (nonexistent file)" \
  ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$TMP/definitely-not-here.mp4"
NEG_RC=$?
[ "$NEG_RC" -ne 0 ] \
  || abort_control "ffprobe unexpectedly succeeded on a nonexistent file"
record control-negative PASS "ffprobe exited $NEG_RC"

# ─────────────────────────────── build ──────────────────────────────────────

if ! log_cmd "cargo build --release" \
  bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" cargo build --release; then
  echo "build failed; full output in $LOG" >&2
  exit 4
fi
[ -x "$SERVER_BIN" ] || {
  echo "missing binary $SERVER_BIN" >&2
  exit 4
}
[ -x "$AGENT_BIN" ] || {
  echo "missing binary $AGENT_BIN" >&2
  exit 4
}

# ───────────────────────────── start server ─────────────────────────────────

HTTP_PORT=$(pick_port)
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
ONVIF_PORT=$(pick_port)
while [ "$RTMP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$HTTP_PORT" ] \
   || [ "$ONVIF_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$RTMP_PORT" ] \
   || [ "$ONVIF_PORT" = "$RTMP_PORT" ] || [ "$ONVIF_PORT" = "$RTSP_PORT" ]; do
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
  ONVIF_PORT=$(pick_port)
done

AGENT="onvif-$$"
SECRET="e2e-secret-$$"
mkdir -p "$HLS_DIR" "$AGENT_DATA"

cat >"$SERVER_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR"
public_rtmp_url = "rtmp://127.0.0.1:$RTMP_PORT"

[onvif]
enabled = true
bind = "127.0.0.1:$ONVIF_PORT"
public_base_url = "http://127.0.0.1:$ONVIF_PORT"
EOF

"$SERVER_BIN" --config "$SERVER_CFG" >>"$SERVER_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pid %d http=%d rtmp=%d rtsp=%d onvif=%d\n' \
  "$(date -Is)" "$SERVER_PID" "$HTTP_PORT" "$RTMP_PORT" "$RTSP_PORT" "$ONVIF_PORT" >>"$LOG"

HTTP_OK=0
for _ in $(seq 1 100); do
  code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$HTTP_PORT/health")
  [ "$code" = 200 ] && { HTTP_OK=1; break; }
  sleep 0.1
done
wait_port 127.0.0.1 "$RTMP_PORT" 100 && RTMP_OK=1 || RTMP_OK=0
wait_port 127.0.0.1 "$RTSP_PORT" 100 && RTSP_OK=1 || RTSP_OK=0
wait_port 127.0.0.1 "$ONVIF_PORT" 100 && ONVIF_OK=1 || ONVIF_OK=0
if [ "$HTTP_OK" -ne 1 ] || [ "$RTMP_OK" -ne 1 ] || [ "$RTSP_OK" -ne 1 ] \
   || [ "$ONVIF_OK" -ne 1 ]; then
  record listeners FAIL "http=$HTTP_OK rtmp=$RTMP_OK rtsp=$RTSP_OK onvif=$ONVIF_OK"
  finish
fi
record listeners PASS "http+rtmp+rtsp+onvif listening"

# ─────────────────────── known-negative: no credentials ─────────────────────

cat >"$GET_PROFILES" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"
  xmlns:trt="http://www.onvif.org/ver10/media/wsdl">
  <env:Header/><env:Body>
    <trt:GetProfiles/>
  </env:Body>
</env:Envelope>
EOF

UNAUTH_CODE=$(curl -s --max-time 10 -o /dev/null -w '%{http_code}' -X POST \
  -H 'content-type: application/soap+xml; charset=utf-8' \
  --data-binary @"$GET_PROFILES" \
  "http://127.0.0.1:$ONVIF_PORT/onvif/media_service")
if [ "$UNAUTH_CODE" = 401 ]; then
  record unauthenticated-rejected PASS "GetProfiles without credentials returned 401"
else
  record unauthenticated-rejected FAIL "expected 401, got $UNAUTH_CODE"
fi

# GetSystemDateAndTime is the ONVIF time-sync bootstrap: it must answer with no
# Authorization header and no WS-Security header (onvif-zeep's adjust_time path
# calls it before it has a clock-adjusted digest).
cat >"$GET_TIME" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"
  xmlns:tds="http://www.onvif.org/ver10/device/wsdl">
  <env:Header/><env:Body>
    <tds:GetSystemDateAndTime/>
  </env:Body>
</env:Envelope>
EOF

GET_TIME_CODE=$(curl -s --max-time 10 -o "$GET_TIME_RESP" -w '%{http_code}' -X POST \
  -H 'content-type: application/soap+xml; charset=utf-8' \
  --data-binary @"$GET_TIME" \
  "http://127.0.0.1:$ONVIF_PORT/onvif/device_service")
if [ "$GET_TIME_CODE" = 200 ] \
   && grep -q '<tds:GetSystemDateAndTimeResponse>' "$GET_TIME_RESP" \
   && grep -q '<tt:UTCDateTime>' "$GET_TIME_RESP"; then
  record get-time-unauthenticated PASS "unauthenticated GetSystemDateAndTime answered"
else
  record get-time-unauthenticated FAIL "HTTP $GET_TIME_CODE"
fi

# ─────────────────────────────── start agent ────────────────────────────────

cat >"$AGENT_CFG" <<EOF
server_url = "ws://127.0.0.1:$HTTP_PORT/agent"
agent_id = "$AGENT"
token = "$SECRET"
data_dir = "$AGENT_DATA"
synthetic = true
capture_fps = 1.0
paused = false

[audio]
enabled = true
command = "ffmpeg -hide_banner -loglevel error -re -f lavfi -i sine=frequency=440:sample_rate=48000 -f s16le -ar 48000 -ac 2 -"

[media]
fps = 10
max_width = 640
bitrate_kbps = 1200
audio = true
preset = "ultrafast"
gop_secs = 2
audio_bitrate_kbps = 128
EOF

"$AGENT_BIN" --config "$AGENT_CFG" >>"$AGENT_LOG" 2>&1 &
AGENT_PID=$!
printf '=== %s :: agent pid %d\n' "$(date -Is)" "$AGENT_PID" >>"$LOG"

ONLINE=0
for _ in $(seq 1 100); do
  agent_online && { ONLINE=1; break; }
  sleep 0.1
done
if [ "$ONLINE" -ne 1 ]; then
  record agent-online FAIL "agent did not appear in /api/agents"
  finish
fi
record agent-online PASS "agent connected"

START_BODY=$(curl -s --max-time 30 -X POST -H 'content-type: application/json' -d '{}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/start?token=$SECRET")
if [ "$(json_field "$START_BODY" data.media.active)" = true ] \
   && wait_hls "$HLS_DIR/live/$AGENT" 2 240; then
  record media-start PASS "agent publishing H.264/AAC over RTMP"
else
  record media-start FAIL "start/HLS failed: $START_BODY"
  record get-profiles FAIL "no publisher"
  record ws-discovery FAIL "no publisher"
  record get-stream-uri FAIL "no publisher"
  record rtsp-video FAIL "no publisher"
  record rtsp-audio FAIL "no publisher"
  finish
fi

# ───────────────────────────── WS-Discovery probe ───────────────────────────

PROBE_REPLY=$(python3 - "$ONVIF_PORT" <<'PY'
import socket, sys
probe = '''<?xml version="1.0" encoding="UTF-8"?>
<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope"
 xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing"
 xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"
 xmlns:dn="http://www.onvif.org/ver10/network/wsdl">
<e:Header>
 <w:MessageID>urn:uuid:onvif-e2e-probe</w:MessageID>
 <w:To e:mustUnderstand="true">urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>
 <w:Action e:mustUnderstand="true">http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action>
</e:Header>
<e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types></d:Probe></e:Body>
</e:Envelope>'''
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("127.0.0.1", 0))
s.settimeout(5)
s.sendto(probe.encode(), ("127.0.0.1", 3702))
try:
    data, _ = s.recvfrom(65535)
    print(data.decode("utf-8", "replace"))
except socket.timeout:
    print("")
finally:
    s.close()
PY
)
PROBE_RC=$?
if [ "$PROBE_RC" -ne 0 ]; then
  record ws-discovery FAIL "probe script exited $PROBE_RC"
else
  PROBE_OK=0
  printf '%s' "$PROBE_REPLY" | grep -q '<d:ProbeMatches>' && PROBE_OK=1
  printf '%s' "$PROBE_REPLY" | grep -q 'NetworkVideoTransmitter' && PROBE_OK=$((PROBE_OK + 1))
  printf '%s' "$PROBE_REPLY" | grep -q "http://127.0.0.1:$ONVIF_PORT/onvif/device_service" \
    && PROBE_OK=$((PROBE_OK + 1))
  if [ "$PROBE_OK" -eq 3 ]; then
    record ws-discovery PASS "Probe -> ProbeMatch with types and XAddr"
  else
    record ws-discovery FAIL "unexpected ProbeMatches: $PROBE_REPLY"
  fi
fi

# ─────────────────── GetProfiles over HTTP Basic ────────────────────────────

PROFILES_RESP=$(curl -sS --max-time 10 -X POST \
  -H 'content-type: application/soap+xml; charset=utf-8' \
  -u "$AGENT:$SECRET" \
  --data-binary @"$GET_PROFILES" \
  "http://127.0.0.1:$ONVIF_PORT/onvif/media_service")
if printf '%s' "$PROFILES_RESP" | grep -q '<trt:GetProfilesResponse>' \
   && printf '%s' "$PROFILES_RESP" | grep -q "token=\"$AGENT\""; then
  record get-profiles PASS "Basic-auth GetProfiles lists profile token=$AGENT"
else
  record get-profiles FAIL "unexpected GetProfiles response: $PROFILES_RESP"
fi

# ────────── GetStreamUri over WS-Security UsernameToken (PasswordDigest) ─────

# Home Assistant's onvif-zeep signs requests this way; build the same envelope.
python3 - "$AGENT" "$SECRET" "$GET_STREAM_URI" <<'PY'
import base64, hashlib, os, sys, datetime
agent, secret, path = sys.argv[1], sys.argv[2], sys.argv[3]
nonce = os.urandom(16)
created = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
digest = base64.b64encode(hashlib.sha1(nonce + created.encode() + secret.encode()).digest()).decode()
nonce_b64 = base64.b64encode(nonce).decode()
envelope = '''<?xml version="1.0" encoding="UTF-8"?>
<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"
 xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd"
 xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd"
 xmlns:trt="http://www.onvif.org/ver10/media/wsdl"
 xmlns:tt="http://www.onvif.org/ver10/schema">
 <env:Header>
  <wsse:Security>
   <wsse:UsernameToken>
    <wsse:Username>%s</wsse:Username>
    <wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">%s</wsse:Password>
    <wsse:Nonce>%s</wsse:Nonce>
    <wsu:Created>%s</wsu:Created>
   </wsse:UsernameToken>
  </wsse:Security>
 </env:Header>
 <env:Body>
  <trt:GetStreamUri>
   <trt:StreamSetup><tt:Stream>RTP-Unicast</tt:Stream><tt:Transport><tt:Protocol>RTSP</tt:Protocol></tt:Transport></trt:StreamSetup>
   <trt:ProfileToken>%s</trt:ProfileToken>
  </trt:GetStreamUri>
 </env:Body>
</env:Envelope>''' % (agent, digest, nonce_b64, created, agent)
open(path, "w").write(envelope)
PY

STREAM_URI_CODE=$(curl -sS --max-time 10 -o "$STREAM_URI_RESP" -w '%{http_code}' -X POST \
  -H 'content-type: application/soap+xml; charset=utf-8' \
  --data-binary @"$GET_STREAM_URI" \
  "http://127.0.0.1:$ONVIF_PORT/onvif/media_service" 2>>"$LOG")
RTSP_URL=$(python3 -c '
import re, sys
text = open(sys.argv[1]).read()
m = re.search(r"<tt:Uri>(.*?)</tt:Uri>", text)
print(m.group(1) if m else "")
' "$STREAM_URI_RESP")
if [ "$STREAM_URI_CODE" = 200 ] && printf '%s' "$RTSP_URL" | grep -q '^rtsp://'; then
  record get-stream-uri PASS "WS-Security digest GetStreamUri returned an RTSP URL"
else
  record get-stream-uri FAIL "HTTP $STREAM_URI_CODE, uri=[$RTSP_URL]"
  record rtsp-video FAIL "no RTSP URL"
  record rtsp-audio FAIL "no RTSP URL"
  finish
fi

# The returned URL carries an agent-scoped signed token, never the master secret.
if printf '%s' "$RTSP_URL" | grep -qF "$SECRET"; then
  record get-stream-uri-no-secret FAIL "GetStreamUri returned the master secret"
else
  record get-stream-uri-no-secret PASS "GetStreamUri returned an agent-scoped token"
fi

# ─────────────────────── GetSnapshotUri carries a playback token ────────────

GET_SNAP_URI="$TMP/get-snapshot-uri.xml"
cat >"$GET_SNAP_URI" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<env:Envelope xmlns:env="http://www.w3.org/2003/05/soap-envelope"
  xmlns:trt="http://www.onvif.org/ver10/media/wsdl">
  <env:Header/><env:Body>
    <trt:GetSnapshotUri><trt:ProfileToken>$AGENT</trt:ProfileToken></trt:GetSnapshotUri>
  </env:Body>
</env:Envelope>
EOF

SNAP_URI_RESP="$TMP/snapshot-uri-resp.xml"
SNAP_URI_CODE=$(curl -sS --max-time 10 -o "$SNAP_URI_RESP" -w '%{http_code}' -X POST \
  -H 'content-type: application/soap+xml; charset=utf-8' \
  -u "$AGENT:$SECRET" \
  --data-binary @"$GET_SNAP_URI" \
  "http://127.0.0.1:$ONVIF_PORT/onvif/media_service")
SNAP_URI=$(python3 -c '
import re, sys
text = open(sys.argv[1]).read()
m = re.search(r"<tt:Uri>(.*?)</tt:Uri>", text)
print(m.group(1) if m else "")
' "$SNAP_URI_RESP")
if [ "$SNAP_URI_CODE" = 200 ] && printf '%s' "$SNAP_URI" | grep -q 'snapshot?token=' \
   && ! printf '%s' "$SNAP_URI" | grep -qF "$SECRET"; then
  record get-snapshot-uri-no-secret PASS "GetSnapshotUri returned a scoped token"
else
  record get-snapshot-uri-no-secret FAIL "HTTP $SNAP_URI_CODE uri=[$SNAP_URI]"
fi

# The snapshot URI must return a real JPEG. Without [media].public_base_url the
# URI is relative to the control plane, so prefix the HTTP port when needed.
SNAP_ABS="$SNAP_URI"
case "$SNAP_URI" in
  http://*|https://*) ;;
  *) SNAP_ABS="http://127.0.0.1:$HTTP_PORT$SNAP_URI" ;;
esac
SNAP_IMG="$TMP/onvif-snapshot.jpg"
SNAP_IMG_CODE=$(curl -s -o "$SNAP_IMG" -w '%{http_code}' "$SNAP_ABS")
SNAP_IMG_MAGIC=$(head -c 2 "$SNAP_IMG" 2>/dev/null | od -An -tx1 | tr -d ' \n')
if [ "$SNAP_IMG_CODE" = 200 ] && [ "$SNAP_IMG_MAGIC" = "ffd8" ]; then
  record onvif-snapshot PASS "GetSnapshotUri returns a JPEG"
else
  record onvif-snapshot FAIL "HTTP $SNAP_IMG_CODE magic=$SNAP_IMG_MAGIC"
fi

# Viewer-facing snapshot rejects the master token and no token.
SNAP_NONE=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot")
[ "$SNAP_NONE" = 401 ] \
  && record snapshot-unauthenticated PASS "rejected (401)" \
  || record snapshot-unauthenticated FAIL "expected 401, got $SNAP_NONE"
SNAP_MASTER=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?token=$SECRET")
[ "$SNAP_MASTER" = 401 ] \
  && record snapshot-master-token PASS "rejected (401)" \
  || record snapshot-master-token FAIL "expected 401, got $SNAP_MASTER"

# HLS route rejects the master token, a publish token, and another agent's
# playback token; only the agent's own playback token is accepted.
capture "mint playback token" "$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT"
PLAYBACK=$CAPTURE_OUT
capture "mint playback token (other)" "$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT-other"
OTHER_PLAYBACK=$CAPTURE_OUT
capture "mint publish token" "$SERVER_BIN" --config "$SERVER_CFG" --mint-media-token "$AGENT"
PUBLISH=$CAPTURE_OUT

check_hls_rejected() {
  local label=$1 token=$2
  local code
  code=$(curl -s -o /dev/null -w '%{http_code}' \
    "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$token/index.m3u8")
  if [ "$code" = 401 ] || [ "$code" = 404 ]; then
    record "hls-$label" PASS "rejected ($code)"
  else
    record "hls-$label" FAIL "expected 401/404, got $code"
  fi
}
check_hls_rejected unauthenticated ""
check_hls_rejected master-token "$SECRET"
check_hls_rejected publish-token "$PUBLISH"
check_hls_rejected other-agent "$OTHER_PLAYBACK"

ROUTE_CODE=$(curl -s -o "$TMP/route-index.m3u8" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK/index.m3u8")
if [ "$ROUTE_CODE" = 200 ] && head -n 1 "$TMP/route-index.m3u8" | grep -q '^#EXTM3U'; then
  record hls-route PASS "HTTP 200, playback-token playlist"
else
  record hls-route FAIL "HTTP $ROUTE_CODE or playlist body invalid"
fi

# ──────────────────── RTSP DESCRIBE gate (no SDP) ───────────────────────────
# The agent is still publishing here, so a DESCRIBE resolves to a live stream.
# An unauthenticated and a wrong-token DESCRIBE must each return 401 with the
# Basic challenge and an empty body (no m=/a=rtpmap lines).

# raw_rtsp <port> <request> — send one RTSP request over a raw TCP connection
# and print the full response (head + any Content-Length body).
raw_rtsp() {
  local port=$1 path=$2
  python3 - "$port" "$path" <<'PY'
import socket, sys
port, path = int(sys.argv[1]), sys.argv[2]
req = ("DESCRIBE rtsp://127.0.0.1:%d%s RTSP/1.0\r\n"
       "CSeq: 1\r\nAccept: application/sdp\r\n\r\n") % (port, path)
s = socket.create_connection(("127.0.0.1", port), timeout=8)
try:
    s.settimeout(5)
    s.sendall(req.encode())
    data = b""
    while True:
        chunk = s.recv(4096)
        if not chunk:
            break
        data += chunk
        i = data.find(b"\r\n\r\n")
        if i >= 0:
            head = data[:i].decode("latin-1")
            clen = 0
            for line in head.split("\r\n"):
                if line.lower().startswith("content-length:"):
                    clen = int(line.split(":", 1)[1].strip())
            if len(data) >= i + 4 + clen:
                break
    sys.stdout.write(data.decode("utf-8", "replace"))
finally:
    s.close()
PY
}

check_rtsp_describe_denied() {
  local label=$1 path=$2
  capture "rtsp DESCRIBE denied probe ($label)" raw_rtsp "$RTSP_PORT" "$path"
  local body=$CAPTURE_OUT
  local code
  code=$(printf '%s' "$body" | awk 'NR==1 && /^RTSP\/1\.0 / { print $2 }')
  if [ "$code" = 401 ] \
     && printf '%s' "$body" | grep -q 'WWW-Authenticate: Basic realm="screen-spy"' \
     && ! printf '%s' "$body" | grep -Eq 'm=video|m=audio|a=rtpmap'; then
    record "rtsp-describe-$label" PASS "401 + Basic challenge, no SDP body"
  else
    record "rtsp-describe-$label" FAIL \
      "code=[$code] body=[$(printf '%s' "$body" | tr '\r\n' ' ' | head -c 200)]"
  fi
}

check_rtsp_describe_denied unauthenticated "/live/$AGENT"
check_rtsp_describe_denied wrong-token "/live/$AGENT?token=not-the-token"

# ──────────────────── the returned RTSP URL actually plays ──────────────────

capture "onvif rtsp ffprobe" timeout 15 \
  ffprobe -v error -rtsp_transport tcp -i "$RTSP_URL" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record rtsp-video FAIL "ffprobe could not read the RTSP URL"
  record rtsp-audio FAIL "ffprobe could not read the RTSP URL"
else
  CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'onvif rtsp codecs: %s\n' "$CODECS" >>"$LOG"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record rtsp-video PASS "exactly one video:h264" \
    || record rtsp-video FAIL "want one video:h264, saw [$CODECS]"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record rtsp-audio PASS "exactly one audio:aac" \
    || record rtsp-audio FAIL "want one audio:aac, saw [$CODECS]"
fi

# ───────────────────────────── graceful SIGTERM ─────────────────────────────

kill -TERM "$AGENT_PID" 2>/dev/null
START_NS=$(date +%s%N)
( sleep 5; kill -KILL "$AGENT_PID" 2>/dev/null ) &
KILLER=$!
wait "$AGENT_PID"
AGENT_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
AGENT_MS=$(( ($(date +%s%N) - START_NS) / 1000000 ))
if [ "$AGENT_RC" -eq 0 ]; then
  record sigterm-agent PASS "exited 0 in ${AGENT_MS} ms"
else
  record sigterm-agent FAIL "exit $AGENT_RC after ${AGENT_MS} ms (137 = had to kill)"
fi
AGENT_PID=""

kill -TERM "$SERVER_PID" 2>/dev/null
START_NS=$(date +%s%N)
( sleep 5; kill -KILL "$SERVER_PID" 2>/dev/null ) &
KILLER=$!
wait "$SERVER_PID"
SERVER_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
SERVER_MS=$(( ($(date +%s%N) - START_NS) / 1000000 ))
if [ "$SERVER_RC" -eq 0 ]; then
  record sigterm-server PASS "exited 0 in ${SERVER_MS} ms"
else
  record sigterm-server FAIL "exit $SERVER_RC after ${SERVER_MS} ms (137 = had to kill)"
fi
SERVER_PID=""

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no publisher ffmpeg after shutdown"
else
  printf 'orphans:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

finish
