#!/usr/bin/env bash
# End-to-end gate for the Home Assistant MQTT integration (phase 10).
#
# A synthetic agent connects to the server over WebSocket, the server's MQTT
# bridge announces it through a real (test) broker, and every Home Assistant
# entity and control path is exercised:
#   * retained discovery configs exist for media_start/media_stop/media_active
#     and the camera, on the same HA device
#   * discovery, state and availability never contain the server token, the
#     broker password, a publish URL, or `token=`
#   * the camera image topic receives a JPEG (brief snapshot interval)
#   * a garbage media/start payload is rejected (known-negative control)
#   * PRESS media/start returns ok and a redacted command in command_result
#   * HLS over the authenticated route has exactly one H.264 and one AAC stream
#   * media_active turns on, then turns off after media/stop
#   * media/stop leaves no publisher ffmpeg behind
#   * both server and agent exit 0 on SIGTERM
#
# The broker is the test-only `mqtt-broker` binary from the tests crate, so no
# external service or network pull is involved. Self-testing controls: a
# known-positive MQTT publish/subscribe round-trip, a known-negative rejected
# credential check, and a known-negative garbage media command. A broken
# harness aborts loudly and never prints PASS.
#
# Full output is appended to ~/.cache/larg-logs/$(date +%F).log. The release
# build runs under ~/.local/bin/mnice.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = environment/control/build failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVER_BIN="$ROOT/target/release/screen-spy-server"
AGENT_BIN="$ROOT/target/release/screen-spy-agent"
BROKER_BIN="$ROOT/target/release/mqtt-broker"
MQTT_TOOL="$ROOT/scripts/mqtt_tool.py"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-ha-mqtt-e2e.XXXXXX)
SERVER_CFG="$TMP/server.toml"
AGENT_CFG="$TMP/agent.toml"
HLS_DIR="$TMP/hls"
AGENT_DATA="$TMP/agent-data"
COLLECT_DIR="$TMP/collected"
ROUTE_PLAYLIST="$TMP/route-index.m3u8"
BROKER_LOG="$TMP/broker.out"
SERVER_LOG="$TMP/server.out"
AGENT_LOG="$TMP/agent.out"
START_RESULT="$TMP/start-result.json"
STOP_RESULT="$TMP/stop-result.json"
GARBAGE_RESULT="$TMP/garbage-result.json"

BROKER_PID=""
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
  echo "screen-spy Home Assistant MQTT e2e gate"
  echo "log: $LOG"
  printf '%-28s %-10s %s\n' "ITEM" "RESULT" "DETAIL"
  printf '%-28s %-10s %s\n' "----" "------" "------"
  local key
  for key in "${ORDER[@]}"; do
    printf '%-28s %-10s %s\n' "$key" "${RESULT[$key]:-MISSING}" "${DETAIL[$key]:-}"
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
  [ -n "$BROKER_PID" ] && kill -TERM "$BROKER_PID" 2>/dev/null
  [ -n "$BROKER_PID" ] && kill -KILL "$BROKER_PID" 2>/dev/null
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

pick_port() {
  python3 -c 'import socket
s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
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

topic_seen() {
  cut -f2 "$COLLECT_DIR/manifest.tsv" 2>/dev/null | grep -Fqx "$1"
}

manifest_file_for() {
  awk -F'\t' -v t="$1" '$2 == t { print $5 }' "$COLLECT_DIR/manifest.tsv" 2>/dev/null | tail -n 1
}

has_secret_material() {
  printf '%s' "$1" | grep -Fq \
    -e 'token=' -e 'rtmp://' -e "$SECRET" -e "$MQTT_PASS"
}

mqtt_pubwait() {
  python3 "$MQTT_TOOL" pubwait \
    --port "$MQTT_PORT" --username "$MQTT_USER" --password "$MQTT_PASS" "$@" \
    2>>"$LOG"
}

# ─────────────────────────── environment / build ────────────────────────────

for tool in ffmpeg ffprobe curl python3 pgrep od; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "$tool not found; cannot run the gate" >&2
    exit 2
  }
done
[ -x "$MNICE" ] || {
  echo "mnice not found at $MNICE; long builds must run under mnice" >&2
  exit 2
}
[ -f "$MQTT_TOOL" ] || {
  echo "missing MQTT helper $MQTT_TOOL" >&2
  exit 2
}

# `crates/tests` is not a default workspace member, so build its test broker
# explicitly after the normal release build.
if ! log_cmd "cargo build --release" \
  bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" cargo build --release \
  || ! log_cmd "cargo build --release -p screen-spy-tests --bin mqtt-broker" \
    bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" \
    cargo build --release -p screen-spy-tests --bin mqtt-broker; then
  echo "build failed; full output in $LOG" >&2
  exit 4
fi
for binary in "$SERVER_BIN" "$AGENT_BIN" "$BROKER_BIN"; do
  [ -x "$binary" ] || {
    echo "missing binary $binary" >&2
    exit 4
  }
done

# ───────────────────────────── start test broker ────────────────────────────

HTTP_PORT=$(pick_port)
MQTT_PORT=$(pick_port)
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
while [ "$MQTT_PORT" = "$HTTP_PORT" ] || [ "$MQTT_PORT" = "$RTMP_PORT" ] \
   || [ "$MQTT_PORT" = "$RTSP_PORT" ] || [ "$RTMP_PORT" = "$HTTP_PORT" ] \
   || [ "$RTSP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$RTMP_PORT" ]; do
  MQTT_PORT=$(pick_port)
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
done

AGENT="agent-$$"
SECRET="e2e-secret-$$"
MQTT_USER="gate-user-$$"
MQTT_PASS="gate-pass-$$"
BASE="screen-spy"
mkdir -p "$HLS_DIR" "$AGENT_DATA" "$COLLECT_DIR"

"$BROKER_BIN" "127.0.0.1:$MQTT_PORT" "$MQTT_USER" "$MQTT_PASS" \
  >>"$BROKER_LOG" 2>&1 &
BROKER_PID=$!
printf '=== %s :: broker pid %d port=%d\n' \
  "$(date -Is)" "$BROKER_PID" "$MQTT_PORT" >>"$LOG"

if wait_port 127.0.0.1 "$MQTT_PORT" 100; then
  record broker-listening PASS "mqtt broker on $MQTT_PORT"
else
  record broker-listening FAIL "broker did not listen"
  finish
fi

# Known-positive: a publish must come back through the broker to a subscriber.
ROUNDTRIP=""
ROUNDTRIP_OK=0
for _ in 1 2 3; do
  if ROUNDTRIP=$(mqtt_pubwait --topic "$BASE/control/echo" --payload "known-positive-$$" \
      --filter "$BASE/control/echo" --contains "known-positive-$$" --seconds 5); then
    ROUNDTRIP_OK=1
    break
  fi
  sleep 0.2
done
if [ "$ROUNDTRIP_OK" -eq 1 ]; then
  record control-roundtrip PASS "publish/subscribe round-trip"
else
  abort_control "MQTT publish/subscribe round-trip failed; broker or helper is broken"
fi

# Known-negative: the broker must reject a wrong password, otherwise the
# positive path above proves nothing about authentication.
if python3 "$MQTT_TOOL" authcheck --port "$MQTT_PORT" \
    --username "$MQTT_USER" --password "wrong-$MQTT_PASS" >>"$LOG" 2>&1; then
  record control-auth PASS "bad password rejected"
else
  abort_control "broker accepted a wrong password"
fi

# ───────────────────────────── start server ─────────────────────────────────

cat >"$SERVER_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR"
public_rtmp_url = "rtmp://127.0.0.1:$RTMP_PORT"

[mqtt]
enabled = true
host = "127.0.0.1"
port = $MQTT_PORT
username = "$MQTT_USER"
password = "$MQTT_PASS"
client_id = "screen-spy-gate-$$"
discovery_prefix = "homeassistant"
base_topic = "$BASE"
snapshot_interval_secs = 1
EOF

"$SERVER_BIN" --config "$SERVER_CFG" >>"$SERVER_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pid %d http=%d rtmp=%d rtsp=%d\n' \
  "$(date -Is)" "$SERVER_PID" "$HTTP_PORT" "$RTMP_PORT" "$RTSP_PORT" >>"$LOG"

HTTP_OK=0
for _ in $(seq 1 100); do
  code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$HTTP_PORT/health")
  [ "$code" = 200 ] && { HTTP_OK=1; break; }
  sleep 0.1
done
wait_port 127.0.0.1 "$RTMP_PORT" 100 && RTMP_OK=1 || RTMP_OK=0
wait_port 127.0.0.1 "$RTSP_PORT" 100 && RTSP_OK=1 || RTSP_OK=0
if [ "$HTTP_OK" -ne 1 ] || [ "$RTMP_OK" -ne 1 ] || [ "$RTSP_OK" -ne 1 ]; then
  record server-listening FAIL "http=$HTTP_OK rtmp=$RTMP_OK rtsp=$RTSP_OK"
  finish
fi
record server-listening PASS "http+rtmp+rtsp listening"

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

# ─────────────────── collect discovery / state / availability ───────────────

capture "collect retained discovery, state, availability, snapshots" \
  python3 "$MQTT_TOOL" collect --port "$MQTT_PORT" \
  --username "$MQTT_USER" --password "$MQTT_PASS" \
  --filter "homeassistant/#" --filter "$BASE/$AGENT/#" \
  --out "$COLLECT_DIR" --seconds 6 --min 1
if [ $? -ne 0 ]; then
  record mqtt-collect FAIL "no MQTT messages collected"
  record mqtt-entities FAIL "no discovery"
  record mqtt-secret-free FAIL "nothing to inspect"
  record camera-jpeg FAIL "no snapshot"
  finish
fi
MESSAGES=$(wc -l <"$COLLECT_DIR/manifest.tsv")
record_info mqtt-collect INFO "$MESSAGES messages in 6 s"

MISSING=""
for topic in \
  "homeassistant/button/screen_spy_${AGENT}_media_start/config" \
  "homeassistant/button/screen_spy_${AGENT}_media_stop/config" \
  "homeassistant/binary_sensor/screen_spy_${AGENT}_media_active/config" \
  "homeassistant/camera/screen_spy_${AGENT}_camera/config"; do
  topic_seen "$topic" || MISSING="$MISSING $(basename "$(dirname "$topic")")"
done
if [ -z "$MISSING" ]; then
  record mqtt-entities PASS "media_start/media_stop/media_active/camera announced"
else
  record mqtt-entities FAIL "missing discovery:$MISSING"
fi

if topic_seen "homeassistant/sensor/screen_spy_${AGENT}_media_fps/config" \
   && topic_seen "homeassistant/sensor/screen_spy_${AGENT}_media_bitrate_kbps/config"; then
  record_info mqtt-media-sensors INFO "media_fps + media_bitrate_kbps announced"
else
  record_info mqtt-media-sensors INFO "optional media sensors absent"
fi

# Availability must be online.
AVAIL_FILE=$(manifest_file_for "$BASE/$AGENT/availability")
AVAIL=""
[ -n "$AVAIL_FILE" ] && AVAIL=$(cat "$COLLECT_DIR/$AVAIL_FILE")
if [ "$AVAIL" = online ]; then
  record mqtt-availability PASS "retained availability is online"
else
  record mqtt-availability FAIL "availability payload: [$AVAIL]"
fi

# State must carry the media object the templates read.
STATE_FILE=$(manifest_file_for "$BASE/$AGENT/state")
if [ -n "$STATE_FILE" ] && python3 - "$COLLECT_DIR/$STATE_FILE" <<'PY' 2>>"$LOG"
import json, sys
data = json.load(open(sys.argv[1]))
assert isinstance(data.get("media"), dict), data
assert "active" in data["media"], data
PY
then
  record mqtt-state PASS "state JSON has media.active"
else
  record mqtt-state FAIL "state JSON missing media.active"
fi

# No payload may carry the server token, broker password, token= or a URL.
LEAKS=$(grep -a -r -l -F \
  -e "$SECRET" -e "$MQTT_PASS" -e 'token=' -e 'rtmp://' \
  "$COLLECT_DIR" 2>/dev/null || true)
if [ -z "$LEAKS" ]; then
  record mqtt-secret-free PASS "no token/password/publish URL in MQTT payloads"
else
  printf 'leaking files:\n%s\n' "$LEAKS" >>"$LOG"
  record mqtt-secret-free FAIL "secret material in $(printf '%s' "$LEAKS" | head -n 1)"
fi

# Camera image topic must receive a JPEG.
JPEG_ROWS=$(awk -F'\t' '$2 ~ /\/snapshot$/ { print $5 }' "$COLLECT_DIR/manifest.tsv")
JPEG_OK=0
JPEG_SEEN=0
for file in $JPEG_ROWS; do
  JPEG_SEEN=$((JPEG_SEEN + 1))
  magic=$(head -c 3 "$COLLECT_DIR/$file" | od -An -tx1 | tr -d ' \n')
  [ "$magic" = "ffd8ff" ] && JPEG_OK=1
done
if [ "$JPEG_OK" -eq 1 ]; then
  record camera-jpeg PASS "$JPEG_SEEN snapshot payload(s), JPEG magic"
elif [ "$JPEG_SEEN" -gt 0 ]; then
  record camera-jpeg FAIL "$JPEG_SEEN payload(s), none started with ffd8ff"
else
  record camera-jpeg FAIL "no payload on the camera image topic"
fi

# ───────────────────── known-negative: garbage media command ────────────────

GARBAGE_RC=0
mqtt_pubwait --topic "$BASE/$AGENT/media/start" --payload GARBAGE \
  --filter "$BASE/$AGENT/command_result" --contains '"ok":false' --seconds 10 \
  >"$GARBAGE_RESULT" || GARBAGE_RC=$?
if [ "$GARBAGE_RC" -eq 0 ] && grep -Fq 'media/start expects PRESS' "$GARBAGE_RESULT"; then
  record control-garbage PASS "garbage media/start rejected with ok=false"
else
  abort_control "garbage media/start was not rejected: $(cat "$GARBAGE_RESULT" 2>/dev/null)"
fi

# ─────────────────────── MQTT media/start -> HLS output ─────────────────────

START_NS=$(date +%s%N)
START_RC=0
mqtt_pubwait --topic "$BASE/$AGENT/media/start" --payload PRESS \
  --filter "$BASE/$AGENT/command_result" --contains '"ok":true' --seconds 20 \
  >"$START_RESULT" || START_RC=$?
if [ "$START_RC" -eq 0 ]; then
  record mqtt-media-start PASS "media/start over MQTT returned ok"
else
  record mqtt-media-start FAIL "no ok command_result: $(cat "$START_RESULT" 2>/dev/null)"
  record command-result-token-free FAIL "no start result"
  record hls-output FAIL "no start"
  record hls-video FAIL "no start"
  record hls-audio FAIL "no start"
  record rtsp-video FAIL "no start"
  finish
fi

START_TEXT=$(cat "$START_RESULT")
if ! has_secret_material "$START_TEXT" \
   && grep -Fq '"publish_url":"[redacted]"' "$START_RESULT"; then
  record command-result-token-free PASS "redacted publish_url, no token/password/URL"
else
  record command-result-token-free FAIL "start result leaked material: $START_TEXT"
fi

if ! wait_hls "$HLS_DIR/live/$AGENT" 2 240; then
  record hls-output FAIL "no playlist/2 segments in 60 s"
  record hls-video FAIL "no HLS output"
  record hls-audio FAIL "no HLS output"
  record rtsp-video FAIL "no HLS output"
  finish
fi
FIRST_NS=$(date +%s%N)
FIRST_SEG_MS=$(( (FIRST_NS - START_NS) / 1000000 ))
SEGS=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
record hls-output PASS "$SEGS segments; first playlist in ${FIRST_SEG_MS} ms"

# The HLS route only accepts the agent's scoped playback token, never the
# master token. Mint one the way the server does for `hls_url`, and prove the
# master token is rejected in the path.
PLAYBACK=$("$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT" 2>>"$LOG")
[ -n "$PLAYBACK" ] || abort_control "server printed no playback token for $AGENT"
MASTER_CODE=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$SECRET/index.m3u8")
if [ "$MASTER_CODE" = 401 ]; then
  record hls-master-token PASS "rejected (401)"
else
  record hls-master-token FAIL "expected 401, got $MASTER_CODE"
fi

ROUTE_CODE=$(curl -s -o "$ROUTE_PLAYLIST" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK/index.m3u8")
if [ "$ROUTE_CODE" = 200 ] && head -n 1 "$ROUTE_PLAYLIST" | grep -q '^#EXTM3U'; then
  record hls-route PASS "HTTP 200, playback-token playlist"
else
  record hls-route FAIL "HTTP $ROUTE_CODE or playlist body invalid"
fi

capture "hls route ffprobe streams" timeout 20 \
  ffprobe -v error -allowed_extensions ALL \
  -i "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK/index.m3u8" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record hls-video FAIL "ffprobe failed on the authenticated route"
  record hls-audio FAIL "ffprobe failed on the authenticated route"
else
  CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'hls route codecs: %s\n' "$CODECS" >>"$LOG"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record hls-video PASS "exactly one video:h264" \
    || record hls-video FAIL "want one video:h264, saw [$CODECS]"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record hls-audio PASS "exactly one audio:aac" \
    || record hls-audio FAIL "want one audio:aac, saw [$CODECS]"
fi

# Known-negative: the RTSP egress gate must reject a request without the server
# token and one with a wrong token. The stream is live here.
check_rtsp_denied() {
  local label=$1
  local url=$2
  capture "rtsp egress denied probe ($label)" timeout 15 \
    ffprobe -v error -rtsp_transport tcp -i "$url" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -eq 0 ]; then
    record "rtsp-$label" FAIL "denied probe unexpectedly succeeded"
  else
    record "rtsp-$label" PASS "rejected ($label)"
  fi
}

check_rtsp_denied unauthenticated "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT"
check_rtsp_denied wrong-token "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT?token=not-the-token"

# raw_rtsp <port> <request> — send one RTSP request over a raw TCP connection
# and print the full response (head + any Content-Length body). The DESCRIBE
# gate is observed directly here: 401 status, the Basic challenge, and no SDP.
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

# check_rtsp_describe_denied <label> <path> — an unauthenticated/wrong-token
# DESCRIBE must be 401 with the Basic challenge and an empty body (no SDP).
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

capture "rtsp egress probe" timeout 15 \
  ffprobe -v error -rtsp_transport tcp \
  -i "rtsp://$AGENT:$SECRET@127.0.0.1:$RTSP_PORT/live/$AGENT" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record rtsp-video FAIL "ffprobe could not read the RTSP stream"
  record_info rtsp-audio ABSENT "no media served"
else
  RTSP_CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'rtsp codecs: %s\n' "$RTSP_CODECS" >>"$LOG"
  printf '%s\n' "$RTSP_CODECS" | grep -q 'video:h264' \
    && record rtsp-video PASS "video:h264" \
    || record rtsp-video FAIL "no video:h264: [$RTSP_CODECS]"
  if printf '%s\n' "$RTSP_CODECS" | grep -q 'audio:'; then
    record_info rtsp-audio PRESENT "$RTSP_CODECS"
  else
    record_info rtsp-audio ABSENT "no audio track in the RTSP output"
  fi
fi

# media_active must turn on from the state topic.
ACTIVE_OUT="$TMP/active-state.json"
ACTIVE_RC=0
mqtt_pubwait --filter "$BASE/$AGENT/state" --expect-json media.active=true \
  --seconds 10 >"$ACTIVE_OUT" || ACTIVE_RC=$?
if [ "$ACTIVE_RC" -eq 0 ]; then
  record media-active-on PASS "state reported media.active=true"
else
  record media-active-on FAIL "state never reported media.active=true"
fi

# ─────────────────────────────── MQTT media/stop ────────────────────────────

STOP_RC=0
mqtt_pubwait --topic "$BASE/$AGENT/media/stop" --payload PRESS \
  --filter "$BASE/$AGENT/command_result" --contains '"ok":true' --seconds 20 \
  >"$STOP_RESULT" || STOP_RC=$?
if [ "$STOP_RC" -eq 0 ]; then
  record mqtt-media-stop PASS "media/stop over MQTT returned ok"
else
  record mqtt-media-stop FAIL "no ok command_result: $(cat "$STOP_RESULT" 2>/dev/null)"
fi

OFF_OUT="$TMP/off-state.json"
OFF_RC=0
mqtt_pubwait --filter "$BASE/$AGENT/state" --expect-json media.active=false \
  --seconds 10 >"$OFF_OUT" || OFF_RC=$?
if [ "$OFF_RC" -eq 0 ]; then
  record media-active-off PASS "state reported media.active=false"
else
  record media-active-off FAIL "state never reported media.active=false"
fi

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no publisher ffmpeg left after stop"
else
  printf 'orphans after stop:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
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
  record no-orphans-final PASS "no publisher ffmpeg after shutdown"
else
  printf 'final orphans:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans-final FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

finish
