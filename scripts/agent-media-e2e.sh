#!/usr/bin/env bash
# End-to-end gate for agent-driven RTMP publishing (phase 9b).
#
# A synthetic screen-spy agent captures frames and system audio, the server
# mints an RTMP URL, and POST /media/start makes the agent's own ffmpeg publish
# H.264/AAC. The gate then proves:
#   * HLS over the authenticated route has exactly one H.264 and one AAC stream
#   * RTSP egress has exactly one H.264 and one AAC stream, over both
#     TCP-interleaved (-rtsp_transport tcp) and UDP (ffprobe's default)
#   * StopMedia reports inactive and leaves no publisher ffmpeg behind
#   * audio=false starts and stops cleanly
#   * both processes exit 0 on SIGTERM
#
# Self-testing controls: a known-positive ffmpeg sample that ffprobe must see as
# h264+aac, and known-negative ffprobe/auth probes that must fail. A broken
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
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-agent-media-e2e.XXXXXX)
SERVER_CFG="$TMP/server.toml"
AGENT_CFG="$TMP/agent.toml"
HLS_DIR="$TMP/hls"
AGENT_DATA="$TMP/agent-data"
POS_MP4="$TMP/positive.mp4"
ROUTE_PLAYLIST="$TMP/route-index.m3u8"
SERVER_LOG="$TMP/server.out"
AGENT_LOG="$TMP/agent.out"

SERVER_PID=""
AGENT_PID=""
GATE_FAIL=0
SERVER_RC=""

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
  echo "screen-spy agent media e2e gate"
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

# highest_segment <dir> — highest N among strictly named segN.ts files, or
# empty when there is none.
highest_segment() {
  find "$1" -maxdepth 1 -type f -name 'seg*.ts' 2>/dev/null \
    | sed -n 's#.*/seg\([0-9][0-9]*\)\.ts$#\1#p' \
    | sort -n | tail -n 1
}

# media_sequence <playlist> — the first #EXT-X-MEDIA-SEQUENCE value, or empty.
media_sequence() {
  sed -n 's/^#EXT-X-MEDIA-SEQUENCE:\([0-9][0-9]*\)$/\1/p' "$1" 2>/dev/null | head -n 1
}

# wait_segment_after <dir> <after_seq> <tries_250ms> — wait until a segN.ts with
# N > after_seq exists (i.e. the reconnected packager has cut a new segment).
wait_segment_after() {
  local dir=$1 after=$2 tries=$3 i=0 n
  while [ "$i" -lt "$tries" ]; do
    n=$(highest_segment "$dir")
    if [ -n "$n" ] && [ "$n" -gt "$after" ]; then
      return 0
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

for tool in ffmpeg ffprobe curl python3 pgrep sha256sum stat; do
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
while [ "$RTMP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$HTTP_PORT" ] \
   || [ "$RTSP_PORT" = "$RTMP_PORT" ]; do
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
done

AGENT="agent-$$"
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
  record listeners FAIL "http=$HTTP_OK rtmp=$RTMP_OK rtsp=$RTSP_OK"
  finish
fi
record listeners PASS "http+rtmp+rtsp listening"

# Known-negative: media control requires the server token.
UNAUTH_CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/start")
[ "$UNAUTH_CODE" = 401 ] \
  && record control-negative-auth PASS "unauthenticated start returned 401" \
  || abort_control "unauthenticated media start returned $UNAUTH_CODE, expected 401"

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
record agent-online PASS "agent connected with media capability"

# ─────────────────────────── POST start -> HLS ──────────────────────────────

START_NS=$(date +%s%N)
START_BODY=$(curl -s -X POST -H 'content-type: application/json' -d '{}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/start?token=$SECRET")
START_RC=$?
START_ACTIVE=$(json_field "$START_BODY" data.media.active)
if [ "$START_RC" -eq 0 ] && [ "$START_ACTIVE" = true ]; then
  record media-start PASS "POST /media/start reported active"
else
  record media-start FAIL "start failed: $START_BODY"
  record hls-output FAIL "no start"
  record hls-video FAIL "no start"
  record hls-audio FAIL "no start"
  record rtsp-tcp-video FAIL "no start"
  record rtsp-tcp-audio FAIL "no start"
  record rtsp-udp-video FAIL "no start"
  record rtsp-udp-audio FAIL "no start"
  finish
fi

if ! wait_hls "$HLS_DIR/live/$AGENT" 2 240; then
  record hls-output FAIL "no playlist/2 segments in 60 s"
  record hls-video FAIL "no HLS output"
  record hls-audio FAIL "no HLS output"
  record rtsp-tcp-video FAIL "no HLS output"
  record rtsp-tcp-audio FAIL "no HLS output"
  record rtsp-udp-video FAIL "no HLS output"
  record rtsp-udp-audio FAIL "no HLS output"
  finish
fi
FIRST_NS=$(date +%s%N)
FIRST_SEG_MS=$(( (FIRST_NS - START_NS) / 1000000 ))
SEGS=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
record hls-output PASS "$SEGS segments; first playlist in ${FIRST_SEG_MS} ms"

# Mint the agent's scoped playback token (HLS/snapshot URLs use it, never the
# master token), plus a publish token and a second agent's playback token for
# the known-negative controls.
capture "mint playback token" "$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT"
PLAYBACK=$CAPTURE_OUT
capture "mint publish token" "$SERVER_BIN" --config "$SERVER_CFG" --mint-media-token "$AGENT"
PUBLISH=$CAPTURE_OUT
capture "mint playback token (other)" "$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT-other"
OTHER_PLAYBACK=$CAPTURE_OUT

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

# Known-negative controls: no token, the master token, a publish token, and
# another agent's playback token must all be rejected.
check_hls_rejected unauthenticated ""
check_hls_rejected master-token "$SECRET"
check_hls_rejected publish-token "$PUBLISH"
check_hls_rejected other-agent "$OTHER_PLAYBACK"

# The playlist through the authenticated HTTP route with the valid playback token.
ROUTE_CODE=$(curl -s -o "$ROUTE_PLAYLIST" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK/index.m3u8")
if [ "$ROUTE_CODE" = 200 ] && head -n 1 "$ROUTE_PLAYLIST" | grep -q '^#EXTM3U'; then
  record hls-route PASS "HTTP 200, playback-token playlist"
else
  record hls-route FAIL "HTTP $ROUTE_CODE or playlist body invalid"
fi

# Exactly one H.264 and one AAC, read through that route rather than disk.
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

# ─────────────────────────────── RTSP egress ────────────────────────────────

# Known-negative: unauthenticated and wrong-token RTSP probes must be rejected
# by the egress gate. The stream is live here, so a nonzero ffprobe means the
# gate refused it (not that the stream is missing).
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

# Fetch the RTSP URL the server actually returns; it must carry a signed,
# agent-scoped token and never the master secret.
capture "media info (rtsp url)" curl -fsS \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media?token=$SECRET"
if [ $? -eq 0 ]; then
  RTSP_URL=$(json_field "$CAPTURE_OUT" rtsp_url)
  if printf '%s' "$RTSP_URL" | grep -q '^rtsp://' \
     && ! printf '%s' "$RTSP_URL" | grep -qF "$SECRET"; then
    record media-rtsp-url-no-secret PASS "rtsp_url carries an agent-scoped token"
  else
    record media-rtsp-url-no-secret FAIL "rtsp_url=[$RTSP_URL]"
  fi
else
  RTSP_URL=""
  record media-rtsp-url-no-secret FAIL "GET /api/agents/$AGENT/media failed"
fi

# ffprobe the RTSP egress over one transport and require exactly one H.264 and
# exactly one AAC stream (no weaker "at least one" check). The URL is passed in,
# so the admin path (master token) and the returned signed-token URL are both
# exercised by the same strength check.
check_rtsp_url() {
  local label=$1
  local url=$2
  local transport=${3:-}
  local args=()
  [ -n "$transport" ] && args=(-rtsp_transport "$transport")
  capture "rtsp egress probe ($label)" timeout 15 \
    ffprobe -v error "${args[@]}" -i "$url" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -ne 0 ]; then
    record "rtsp-$label-video" FAIL "ffprobe could not read the RTSP stream"
    record "rtsp-$label-audio" FAIL "ffprobe could not read the RTSP stream"
    return
  fi
  local codecs
  codecs=$(codecs_of_json "$CAPTURE_OUT")
  printf 'rtsp %s codecs: %s\n' "$label" "$codecs" >>"$LOG"
  [ "$(printf '%s\n' "$codecs" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record "rtsp-$label-video" PASS "exactly one video:h264" \
    || record "rtsp-$label-video" FAIL "want one video:h264, saw [$codecs]"
  [ "$(printf '%s\n' "$codecs" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record "rtsp-$label-audio" PASS "exactly one audio:aac" \
    || record "rtsp-$label-audio" FAIL "want one audio:aac, saw [$codecs]"
}

# Admin/back-compat path: the master token still plays over both transports.
check_rtsp_url tcp "rtsp://$AGENT:$SECRET@127.0.0.1:$RTSP_PORT/live/$AGENT" tcp
check_rtsp_url udp "rtsp://$AGENT:$SECRET@127.0.0.1:$RTSP_PORT/live/$AGENT" ""

# The returned signed-token URL plays over both transports too.
if [ -n "$RTSP_URL" ]; then
  check_rtsp_url returned-tcp "$RTSP_URL" tcp
  check_rtsp_url returned-udp "$RTSP_URL" ""
else
  record rtsp-returned-tcp-video FAIL "no returned URL"
  record rtsp-returned-tcp-audio FAIL "no returned URL"
  record rtsp-returned-udp-video FAIL "no returned URL"
  record rtsp-returned-udp-audio FAIL "no returned URL"
fi

# Media info reports the same active publisher and audio capability flags.
INFO_BODY=$(curl -s "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media?token=$SECRET")
INFO_ACTIVE=$(json_field "$INFO_BODY" media_status.active)
INFO_AUDIO=$(json_field "$INFO_BODY" media_status.audio)
INFO_HLS_AUDIO=$(json_field "$INFO_BODY" audio.hls)
INFO_RTSP_AUDIO=$(json_field "$INFO_BODY" audio.rtsp)
if [ "$INFO_ACTIVE" = true ] && [ "$INFO_AUDIO" = true ] \
   && [ "$INFO_HLS_AUDIO" = true ] && [ "$INFO_RTSP_AUDIO" = true ]; then
  record media-info PASS "active, audio=true, hls_audio=true, rtsp_audio=true"
else
  record media-info FAIL "unexpected JSON: $INFO_BODY"
fi

# The returned HLS and snapshot URLs carry the scoped token, never the master
# secret.
INFO_HLS=$(json_field "$INFO_BODY" hls_url)
INFO_SNAP=$(json_field "$INFO_BODY" snapshot_url)
if printf '%s' "$INFO_HLS" | grep -q '/media/hls/' \
   && ! printf '%s' "$INFO_HLS" | grep -qF "$SECRET" \
   && printf '%s' "$INFO_SNAP" | grep -q 'snapshot?token=' \
   && ! printf '%s' "$INFO_SNAP" | grep -qF "$SECRET"; then
  record media-urls-no-secret PASS "hls_url and snapshot_url carry scoped tokens"
else
  record media-urls-no-secret FAIL "hls=[$INFO_HLS] snapshot=[$INFO_SNAP]"
fi

# The snapshot route's viewer-facing `?token=` takes the same scoped playback
# token and rejects the master token, a publish token, and another agent's
# token. The agent is live here, so the valid token returns a real JPEG.
SNAP_NONE=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot")
[ "$SNAP_NONE" = 401 ] \
  && record snapshot-unauthenticated PASS "rejected (401)" \
  || record snapshot-unauthenticated FAIL "expected 401, got $SNAP_NONE"

check_snapshot_rejected() {
  local label=$1 token=$2
  local code
  code=$(curl -s -o /dev/null -w '%{http_code}' \
    "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?token=$token")
  if [ "$code" = 401 ]; then
    record "snapshot-$label" PASS "rejected (401)"
  else
    record "snapshot-$label" FAIL "expected 401, got $code"
  fi
}
check_snapshot_rejected master-token "$SECRET"
check_snapshot_rejected publish-token "$PUBLISH"
check_snapshot_rejected other-agent "$OTHER_PLAYBACK"

SNAP_CODE=$(curl -s -o "$TMP/snapshot.jpg" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?token=$PLAYBACK")
SNAP_MAGIC=$(head -c 2 "$TMP/snapshot.jpg" 2>/dev/null | od -An -tx1 | tr -d ' \n')
if [ "$SNAP_CODE" = 200 ] && [ "$SNAP_MAGIC" = "ffd8" ]; then
  record snapshot-playback-token PASS "HTTP 200 JPEG"
else
  record snapshot-playback-token FAIL "HTTP $SNAP_CODE magic=$SNAP_MAGIC"
fi

# Resource sample while ffmpeg is publishing.
FFMPEG_PID=$(pgrep -P "$AGENT_PID" -f '^ffmpeg' | head -n 1)
if [ -n "$FFMPEG_PID" ] && [ -r "/proc/$FFMPEG_PID/stat" ] && [ -r "/proc/$AGENT_PID/stat" ]; then
  TICKS=$(getconf CLK_TCK 2>/dev/null || echo 100)
  A0=$(awk '{ print $14 + $15 }' "/proc/$AGENT_PID/stat")
  F0=$(awk '{ print $14 + $15 }' "/proc/$FFMPEG_PID/stat")
  sleep 1
  A1=$(awk '{ print $14 + $15 }' "/proc/$AGENT_PID/stat")
  F1=$(awk '{ print $14 + $15 }' "/proc/$FFMPEG_PID/stat")
  ARSS=$(awk '/^VmRSS:/ { print $2 }' "/proc/$AGENT_PID/status")
  FRSS=$(awk '/^VmRSS:/ { print $2 }' "/proc/$FFMPEG_PID/status")
  ACPU=$(awk -v a="$A0" -v b="$A1" -v t="$TICKS" 'BEGIN { printf "%.1f", (b - a) * 100 / t }')
  FCPU=$(awk -v a="$F0" -v b="$F1" -v t="$TICKS" 'BEGIN { printf "%.1f", (b - a) * 100 / t }')
  record_info resources INFO \
    "agent RSS ${ARSS:-?} kB CPU ${ACPU}%; ffmpeg RSS ${FRSS:-?} kB CPU ${FCPU}%"
else
  record_info resources UNKNOWN "publisher ffmpeg not found under agent pid $AGENT_PID"
fi

# ─────────────────────────────── POST stop ──────────────────────────────────

STOP_BODY=$(curl -s -X POST \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/stop?token=$SECRET")
STOP_ACTIVE=$(json_field "$STOP_BODY" data.media.active)
if [ "$STOP_ACTIVE" = false ]; then
  record media-stop PASS "POST /media/stop reported inactive"
else
  record media-stop FAIL "stop did not report inactive: $STOP_BODY"
fi

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no publisher ffmpeg left after stop"
else
  printf 'orphans after stop:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

# ───────────────── reconnect: segment numbering is monotonic ────────────────
#
# Re-publish the same agent after a stop. A fresh packager must resume past the
# highest segment already on disk: the new highest segment number strictly
# increases, the previously-highest segment file is not rewritten, and
# #EXT-X-MEDIA-SEQUENCE never moves backwards (Limit 3 in
# prototype/arcly-media/REPORT-limits.md).

# Let the previous packager flush its final segment and the directory settle so
# the baseline cannot move underneath us.
PREV_COUNT=""
STABLE=0
for _ in $(seq 1 40); do
  CUR_COUNT=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' 2>/dev/null | wc -l)
  if [ "$CUR_COUNT" = "$PREV_COUNT" ]; then
    STABLE=$((STABLE + 1))
    [ "$STABLE" -ge 4 ] && break
  else
    STABLE=0
  fi
  PREV_COUNT=$CUR_COUNT
  sleep 0.25
done

OLD_HIGH=$(highest_segment "$HLS_DIR/live/$AGENT")
OLD_MEDIA_SEQ=$(media_sequence "$HLS_DIR/live/$AGENT/index.m3u8")
OLD_FILE="$HLS_DIR/live/$AGENT/seg$OLD_HIGH.ts"
OLD_INODE=$(stat -c '%i' "$OLD_FILE" 2>/dev/null || true)
OLD_SHA=$(sha256sum "$OLD_FILE" 2>/dev/null | awk '{print $1}')
printf 'reconnect baseline: highest=%s media_sequence=%s inode=%s sha=%s\n' \
  "$OLD_HIGH" "$OLD_MEDIA_SEQ" "$OLD_INODE" "$OLD_SHA" >>"$LOG"
if [ -n "$OLD_HIGH" ] && [ -n "$OLD_MEDIA_SEQ" ] && [ -n "$OLD_SHA" ]; then
  record reconnect-baseline PASS "run 1 highest=seg$OLD_HIGH seq=$OLD_MEDIA_SEQ"
else
  record reconnect-baseline FAIL \
    "run 1 baseline incomplete: seg=[$OLD_HIGH] seq=[$OLD_MEDIA_SEQ] sha=[$OLD_SHA]"
fi

RESTART_BODY=$(curl -s -X POST -H 'content-type: application/json' -d '{}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/start?token=$SECRET")
RESTART_ACTIVE=$(json_field "$RESTART_BODY" data.media.active)
if [ "$RESTART_ACTIVE" = true ]; then
  record reconnect-start PASS "second start reported active"
  if wait_segment_after "$HLS_DIR/live/$AGENT" "${OLD_HIGH:-0}" 240; then
    NEW_HIGH=$(highest_segment "$HLS_DIR/live/$AGENT")
    NEW_MEDIA_SEQ=$(media_sequence "$HLS_DIR/live/$AGENT/index.m3u8")
    NEW_INODE=$(stat -c '%i' "$OLD_FILE" 2>/dev/null || true)
    NEW_SHA=$(sha256sum "$OLD_FILE" 2>/dev/null | awk '{print $1}')
    printf 'reconnect result: highest=%s media_sequence=%s old_inode=%s old_sha=%s\n' \
      "$NEW_HIGH" "$NEW_MEDIA_SEQ" "$NEW_INODE" "$NEW_SHA" >>"$LOG"

    if [ -n "$NEW_HIGH" ] && [ -n "$OLD_HIGH" ] && [ "$NEW_HIGH" -gt "$OLD_HIGH" ]; then
      record reconnect-highest PASS "seg$OLD_HIGH -> seg$NEW_HIGH"
    else
      record reconnect-highest FAIL "highest did not advance: [$OLD_HIGH] -> [$NEW_HIGH]"
    fi

    # A reused inode alone proves nothing (the old bug overwrote seg0.ts in
    # place), so compare the content hash as well.
    if [ -n "$OLD_INODE" ] && [ "$NEW_INODE" = "$OLD_INODE" ] \
       && [ -n "$OLD_SHA" ] && [ "$NEW_SHA" = "$OLD_SHA" ]; then
      record reconnect-old-file-intact PASS "seg$OLD_HIGH.ts unchanged (inode+sha256)"
    else
      record reconnect-old-file-intact FAIL \
        "seg$OLD_HIGH.ts changed: inode [$OLD_INODE]->[$NEW_INODE] sha [$OLD_SHA]->[$NEW_SHA]"
    fi

    if [ -n "$NEW_MEDIA_SEQ" ] && [ -n "$OLD_MEDIA_SEQ" ] \
       && [ "$NEW_MEDIA_SEQ" -ge "$OLD_MEDIA_SEQ" ]; then
      record reconnect-media-sequence PASS "$OLD_MEDIA_SEQ -> $NEW_MEDIA_SEQ"
    else
      record reconnect-media-sequence FAIL \
        "media sequence went backwards: [$OLD_MEDIA_SEQ] -> [$NEW_MEDIA_SEQ]"
    fi
  else
    record reconnect-highest FAIL "no segment beyond seg${OLD_HIGH:-?} in 60 s"
    record reconnect-old-file-intact FAIL "no new segment"
    record reconnect-media-sequence FAIL "no new segment"
  fi
else
  record reconnect-start FAIL "second start failed: $RESTART_BODY"
  record reconnect-highest FAIL "no second start"
  record reconnect-old-file-intact FAIL "no second start"
  record reconnect-media-sequence FAIL "no second start"
fi

RESTART_STOP=$(curl -s -X POST \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/stop?token=$SECRET")
RESTART_STOP_ACTIVE=$(json_field "$RESTART_STOP" data.media.active)
[ "$RESTART_STOP_ACTIVE" = false ] \
  && record reconnect-stop PASS "stopped cleanly" \
  || record reconnect-stop FAIL "stop did not report inactive: $RESTART_STOP"

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record reconnect-no-orphans PASS "no publisher ffmpeg left after reconnect stop"
else
  printf 'orphans after reconnect stop:\n%s\n' "$ORPHANS" >>"$LOG"
  record reconnect-no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

# ───────────────────────────── audio=false brief ────────────────────────────

VIDEO_BODY=$(curl -s -X POST -H 'content-type: application/json' \
  -d '{"fps":5,"max_width":320,"audio":false}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/start?token=$SECRET")
VIDEO_ACTIVE=$(json_field "$VIDEO_BODY" data.media.active)
VIDEO_AUDIO=$(json_field "$VIDEO_BODY" data.media.audio)
sleep 1
VIDEO_STATUS=$(curl -s "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media?token=$SECRET")
VIDEO_STATUS_ACTIVE=$(json_field "$VIDEO_STATUS" media_status.active)
if [ "$VIDEO_ACTIVE" = true ] && [ "$VIDEO_AUDIO" = false ] \
   && [ "$VIDEO_STATUS_ACTIVE" = true ]; then
  record video-only-start PASS "active with audio=false"
else
  record video-only-start FAIL "start body: $VIDEO_BODY; status: $VIDEO_STATUS"
fi
VIDEO_STOP=$(curl -s -X POST \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/stop?token=$SECRET")
VIDEO_STOP_ACTIVE=$(json_field "$VIDEO_STOP" data.media.active)
[ "$VIDEO_STOP_ACTIVE" = false ] \
  && record video-only-stop PASS "stopped cleanly" \
  || record video-only-stop FAIL "stop did not report inactive: $VIDEO_STOP"

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans-video-only PASS "no publisher ffmpeg left after stop"
else
  printf 'orphans after video-only stop:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans-video-only FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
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
