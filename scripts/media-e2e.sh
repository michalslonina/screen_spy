#!/usr/bin/env bash
# End-to-end gate for the screen-spy live media plane (phase 9a).
#
# Self-testing:
#   * known-positive: ffmpeg makes H.264/AAC, ffprobe sees both
#   * known-negative: ffprobe exits nonzero on a missing file, and the HLS
#     route rejects a bad token instead of serving media
# Both controls abort loudly; a broken harness never prints PASS.
#
# Full command output is appended to ~/.cache/larg-logs/$(date +%F).log.
# The release build runs under ~/.local/bin/mnice.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = environment/control/build failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BIN="$ROOT/target/release/screen-spy-server"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-media-e2e.XXXXXX)
CFG="$TMP/server.toml"
HLS_DIR="$TMP/hls"
POS_MP4="$TMP/positive.mp4"
ROUTE_PLAYLIST="$TMP/route-index.m3u8"
PUB_LOG="$TMP/publisher.log"
PUB_LOG_B="$TMP/publisher-b.log"
PUB_LOG_C="$TMP/publisher-c.log"
PUB_LOG_D="$TMP/publisher-d.log"

SERVER_PID=""
PUB_PID=""
PUB_PID_B=""
PUB_PID_C=""
PUB_PID_D=""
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
  echo "screen-spy live media e2e gate"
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
  [ -n "$PUB_PID" ] && kill -TERM "$PUB_PID" 2>/dev/null
  [ -n "$PUB_PID_B" ] && kill -TERM "$PUB_PID_B" 2>/dev/null
  [ -n "$PUB_PID_C" ] && kill -TERM "$PUB_PID_C" 2>/dev/null
  [ -n "$PUB_PID_D" ] && kill -TERM "$PUB_PID_D" 2>/dev/null
  if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill -KILL "$SERVER_PID" 2>/dev/null
  fi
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
for key in sys.argv[1].split("."):
    d = d.get(key) if isinstance(d, dict) else None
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
[ -x "$BIN" ] || {
  echo "missing binary $BIN" >&2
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

AGENT="med-$$"
AGENT_B="med-b-$$"
AGENT_C="med-c-$$"
AGENT_D="med-d-$$"
SECRET="e2e-secret-$$"
mkdir -p "$HLS_DIR"

cat >"$CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR"
EOF

"$BIN" --config "$CFG" >>"$LOG" 2>&1 &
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

# Known-negative for auth: the route must not serve without the server token.
BAD_CODE=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/not-the-token/index.m3u8")
case "$BAD_CODE" in
  401|404) record control-negative-auth PASS "bad token returned $BAD_CODE" ;;
  *) abort_control "HLS route served or errored unexpectedly for a bad token: HTTP $BAD_CODE" ;;
esac

capture "mint publish token" "$BIN" --config "$CFG" --mint-media-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no publish token"
TOKEN=$CAPTURE_OUT
printf '=== publish token: %s\n' "$TOKEN" >>"$LOG"

capture "mint publish token for agent B" "$BIN" --config "$CFG" --mint-media-token "$AGENT_B"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no publish token for $AGENT_B"
TOKEN_B=$CAPTURE_OUT
printf '=== publish token B: %s\n' "$TOKEN_B" >>"$LOG"

capture "mint publish token for agent C (RTSP)" "$BIN" --config "$CFG" --mint-media-token "$AGENT_C"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no publish token for $AGENT_C"
TOKEN_C=$CAPTURE_OUT
printf '=== publish token C: %s\n' "$TOKEN_C" >>"$LOG"

capture "mint publish token for agent D (RTSP/UDP)" "$BIN" --config "$CFG" --mint-media-token "$AGENT_D"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no publish token for $AGENT_D"
TOKEN_D=$CAPTURE_OUT
printf '=== publish token D: %s\n' "$TOKEN_D" >>"$LOG"

# ─────────────────────────── RTMP -> HLS (H.264+AAC) ────────────────────────

ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 25 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f flv "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT?token=$TOKEN" \
  >"$PUB_LOG" 2>&1 &
PUB_PID=$!
printf '=== %s :: publisher pid %d\n' "$(date -Is)" "$PUB_PID" >>"$LOG"

if ! wait_hls "$HLS_DIR/live/$AGENT" 2 100; then
  record rtmp-to-hls FAIL "no playlist/2 segments in 25 s"
  record hls-route FAIL "no HLS output"
  record hls-video FAIL "no HLS output"
  record hls-audio FAIL "no HLS output"
  record rtsp-tcp-video FAIL "no HLS output"
  record rtsp-tcp-audio FAIL "no HLS output"
  record rtsp-udp-video FAIL "no HLS output"
  record rtsp-udp-audio FAIL "no HLS output"
  finish
fi
SEGS=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
record rtmp-to-hls PASS "$SEGS segments under live/$AGENT"

# The HLS route now requires the agent's scoped playback token. Mint one for
# each agent and prove the reject list end to end.
capture "mint playback token (A)" "$BIN" --config "$CFG" --mint-playback-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT"
PLAYBACK_A=$CAPTURE_OUT
capture "mint playback token (B)" "$BIN" --config "$CFG" --mint-playback-token "$AGENT_B"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT_B"
PLAYBACK_B=$CAPTURE_OUT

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
check_hls_rejected publish-token "$TOKEN"
check_hls_rejected other-agent "$PLAYBACK_B"

# Playlist through the authenticated route with the valid playback token.
ROUTE_CODE=$(curl -s -o "$ROUTE_PLAYLIST" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK_A/index.m3u8")
if [ "$ROUTE_CODE" = 200 ] && head -n 1 "$ROUTE_PLAYLIST" | grep -q '^#EXTM3U'; then
  record hls-route PASS "HTTP 200, playback-token playlist"
else
  record hls-route FAIL "HTTP $ROUTE_CODE or playlist body invalid"
fi

# A segment through the same route.
SEG=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | sort | tail -n 1)
SEG_NAME=$(basename "$SEG")
SEG_CODE=$(curl -s -o "$TMP/route-segment.ts" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK_A/$SEG_NAME")
if [ "$SEG_CODE" = 200 ] && cmp -s "$SEG" "$TMP/route-segment.ts"; then
  record hls-segment PASS "$SEG_NAME matches disk"
else
  record hls-segment FAIL "HTTP $SEG_CODE for $SEG_NAME"
fi

# The snapshot route's viewer-facing `?token=` takes the same scoped playback
# token and rejects the master token, a publish token, and another agent's
# token. This gate has no connected agent, so a valid token is accepted by the
# auth gate and then fails offline rather than 401ing.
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
check_snapshot_rejected publish-token "$TOKEN"
check_snapshot_rejected other-agent "$PLAYBACK_B"

SNAP_OK=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?token=$PLAYBACK_A")
if [ "$SNAP_OK" != 401 ]; then
  record snapshot-playback-token PASS "accepted by auth (HTTP $SNAP_OK)"
else
  record snapshot-playback-token FAIL "valid playback token was rejected (401)"
fi

capture "hls ffprobe streams" timeout 15 \
  ffprobe -v error -allowed_extensions ALL \
  -i "$HLS_DIR/live/$AGENT/index.m3u8" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record hls-video FAIL "ffprobe failed on the playlist"
  record hls-audio FAIL "ffprobe failed on the playlist"
else
  CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'hls codecs: %s\n' "$CODECS" >>"$LOG"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record hls-video PASS "exactly one video:h264" \
    || record hls-video FAIL "want one video:h264, saw [$CODECS]"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record hls-audio PASS "exactly one audio:aac" \
    || record hls-audio FAIL "want one audio:aac, saw [$CODECS]"
fi

# ─────────────────────────────── RTSP egress ────────────────────────────────

# Restart the publisher so the RTSP probes (returned URL, admin path, and the
# cross-agent negative) are served by one live stream; the first publisher was
# sized for the HLS probes. A second live stream backs the cross-agent
# known-negative, where agent A's playback token must be rejected for B.
kill "$PUB_PID" 2>/dev/null
wait "$PUB_PID" 2>/dev/null
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 60 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f flv "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT?token=$TOKEN" \
  >>"$PUB_LOG" 2>&1 &
PUB_PID=$!

ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 60 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f flv "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT_B?token=$TOKEN_B" \
  >>"$PUB_LOG_B" 2>&1 &
PUB_PID_B=$!
sleep 2

# The cross-agent negative is only meaningful while agent B is live.
B_LIVE=0
if wait_hls "$HLS_DIR/live/$AGENT_B" 1 100; then
  B_LIVE=1
fi

# Known-negative: unauthenticated and wrong-token RTSP probes must be rejected
# by the egress gate. The stream is live here, so a nonzero ffprobe means the
# gate refused it (not that the stream is missing).
check_rtsp_denied() {
  local label=$1
  local url=$2
  capture "rtsp egress denied probe ($label)" timeout 12 \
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

# Fetch the RTSP URL the server actually returns. It must carry a signed,
# agent-scoped playback token and never the master secret.
capture "media info (rtsp url)" curl -fsS \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media?token=$SECRET"
if [ $? -eq 0 ]; then
  MEDIA_INFO=$CAPTURE_OUT
  RTSP_URL_A=$(json_field "$MEDIA_INFO" rtsp_url)
  if printf '%s' "$RTSP_URL_A" | grep -q '^rtsp://' \
     && ! printf '%s' "$RTSP_URL_A" | grep -qF "$SECRET"; then
    record media-rtsp-url-no-secret PASS "rtsp_url carries an agent-scoped token"
  else
    record media-rtsp-url-no-secret FAIL "rtsp_url=[$RTSP_URL_A]"
  fi
else
  RTSP_URL_A=""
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
  capture "rtsp egress probe ($label)" timeout 12 \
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
if [ -n "$RTSP_URL_A" ]; then
  check_rtsp_url returned-tcp "$RTSP_URL_A" tcp
  check_rtsp_url returned-udp "$RTSP_URL_A" ""
else
  record rtsp-returned-tcp-video FAIL "no returned URL"
  record rtsp-returned-tcp-audio FAIL "no returned URL"
  record rtsp-returned-udp-video FAIL "no returned URL"
  record rtsp-returned-udp-audio FAIL "no returned URL"
fi

# Known-negative: agent A's playback token must not unlock agent B's stream.
# Re-point the returned URL's path from /live/A to /live/B; the userinfo still
# carries A's signed token, so the gate must reject it while B is live.
if [ "$B_LIVE" -eq 1 ] && [ -n "$RTSP_URL_A" ]; then
  RTSP_URL_AB=$(printf '%s' "$RTSP_URL_A" | sed "s#/live/$AGENT#/live/$AGENT_B#")
  check_rtsp_denied cross-agent "$RTSP_URL_AB"
else
  record rtsp-cross-agent FAIL "agent B not live or no returned URL"
fi

# ───────────────────── RTSP ingest -> HLS (H.264+AAC) ───────────────────────

# Known-negative control: a real ffmpeg RTSP ANNOUNCE/SETUP/RECORD publisher
# with a wrong publish token must be rejected at RECORD, so it exits nonzero
# and produces no HLS. This proves the positive leg below is not vacuous.
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=320x180:rate=15" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 5 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 30 -pix_fmt yuv420p \
  -c:a aac -b:a 96k -ar 48000 -ac 2 \
  -f rtsp -rtsp_transport tcp \
  "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT_C?token=wrong-publish-token" \
  >"$PUB_LOG_C" 2>&1
BAD_RTSP_RC=$?
BAD_SEGS=$(find "$HLS_DIR/live/$AGENT_C" -maxdepth 1 -type f -name 'seg*.ts' 2>/dev/null | wc -l)
if [ "$BAD_RTSP_RC" -ne 0 ] && [ "$BAD_SEGS" -eq 0 ]; then
  record control-negative-rtsp-publish PASS "wrong publish token rejected (ffmpeg rc=$BAD_RTSP_RC)"
else
  abort_control "RTSP publish with a wrong token was not rejected (rc=$BAD_RTSP_RC, segs=$BAD_SEGS)"
fi

# Positive: a real ffmpeg RTSP/TCP publisher with H.264+AAC must publish end to
# end and HLS must carry exactly one H.264 and one AAC stream.
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 40 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f rtsp -rtsp_transport tcp \
  "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT_C?token=$TOKEN_C" \
  >"$PUB_LOG_C" 2>&1 &
PUB_PID_C=$!
printf '=== %s :: rtsp publisher pid %d\n' "$(date -Is)" "$PUB_PID_C" >>"$LOG"

if ! wait_hls "$HLS_DIR/live/$AGENT_C" 2 120; then
  record rtsp-ingest FAIL "no playlist/2 segments in 30 s"
  record rtsp-ingest-video FAIL "no HLS output"
  record rtsp-ingest-audio FAIL "no HLS output"
else
  RTSP_SEGS=$(find "$HLS_DIR/live/$AGENT_C" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
  record rtsp-ingest PASS "$RTSP_SEGS segments under live/$AGENT_C"

  capture "rtsp-ingest hls ffprobe streams" timeout 15 \
    ffprobe -v error -allowed_extensions ALL \
    -i "$HLS_DIR/live/$AGENT_C/index.m3u8" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -ne 0 ]; then
    record rtsp-ingest-video FAIL "ffprobe failed on the playlist"
    record rtsp-ingest-audio FAIL "ffprobe failed on the playlist"
  else
    RTSP_CODECS=$(codecs_of_json "$CAPTURE_OUT")
    printf 'rtsp-ingest codecs: %s\n' "$RTSP_CODECS" >>"$LOG"
    [ "$(printf '%s\n' "$RTSP_CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
      && record rtsp-ingest-video PASS "exactly one video:h264" \
      || record rtsp-ingest-video FAIL "want one video:h264, saw [$RTSP_CODECS]"
    [ "$(printf '%s\n' "$RTSP_CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
      && record rtsp-ingest-audio PASS "exactly one audio:aac" \
      || record rtsp-ingest-audio FAIL "want one audio:aac, saw [$RTSP_CODECS]"
  fi
fi

# UDP leg: a real ffmpeg RTSP/UDP publisher with H.264+AAC exercises the
# separate audio RTP socket in record_udp (the only functional coverage of that
# branch). HLS must again carry exactly one H.264 and one AAC stream.
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 40 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f rtsp -rtsp_transport udp \
  "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT_D?token=$TOKEN_D" \
  >"$PUB_LOG_D" 2>&1 &
PUB_PID_D=$!
printf '=== %s :: rtsp/udp publisher pid %d\n' "$(date -Is)" "$PUB_PID_D" >>"$LOG"

if ! wait_hls "$HLS_DIR/live/$AGENT_D" 2 120; then
  record rtsp-ingest-udp FAIL "no playlist/2 segments in 30 s"
  record rtsp-ingest-udp-video FAIL "no HLS output"
  record rtsp-ingest-udp-audio FAIL "no HLS output"
else
  RTSP_UDP_SEGS=$(find "$HLS_DIR/live/$AGENT_D" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
  record rtsp-ingest-udp PASS "$RTSP_UDP_SEGS segments under live/$AGENT_D"

  capture "rtsp-ingest-udp hls ffprobe streams" timeout 15 \
    ffprobe -v error -allowed_extensions ALL \
    -i "$HLS_DIR/live/$AGENT_D/index.m3u8" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -ne 0 ]; then
    record rtsp-ingest-udp-video FAIL "ffprobe failed on the playlist"
    record rtsp-ingest-udp-audio FAIL "ffprobe failed on the playlist"
  else
    RTSP_UDP_CODECS=$(codecs_of_json "$CAPTURE_OUT")
    printf 'rtsp-ingest-udp codecs: %s\n' "$RTSP_UDP_CODECS" >>"$LOG"
    [ "$(printf '%s\n' "$RTSP_UDP_CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
      && record rtsp-ingest-udp-video PASS "exactly one video:h264" \
      || record rtsp-ingest-udp-video FAIL "want one video:h264, saw [$RTSP_UDP_CODECS]"
    [ "$(printf '%s\n' "$RTSP_UDP_CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
      && record rtsp-ingest-udp-audio PASS "exactly one audio:aac" \
      || record rtsp-ingest-udp-audio FAIL "want one audio:aac, saw [$RTSP_UDP_CODECS]"
  fi
fi

# Media info endpoint advertises both HLS and RTSP audio capability.
capture "media info" curl -fsS \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media?token=$SECRET"
if [ $? -eq 0 ]; then
  INFO_OK=$(printf '%s' "$CAPTURE_OUT" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    print("parse-error"); sys.exit(0)
ok = (d.get("audio", {}).get("hls") is True
      and d.get("audio", {}).get("rtsp") is True
      and "index.m3u8" in d.get("hls_url", "")
      and "/live/" in d.get("rtsp_url", ""))
print("ok" if ok else "bad")
')
  [ "$INFO_OK" = ok ] \
    && record media-info PASS "hls_audio=true rtsp_audio=true" \
    || record media-info FAIL "unexpected JSON: $CAPTURE_OUT"

  # The HLS and snapshot URLs returned to a viewer also carry the scoped token,
  # never the master secret.
  INFO_HLS=$(json_field "$CAPTURE_OUT" hls_url)
  INFO_SNAP=$(json_field "$CAPTURE_OUT" snapshot_url)
  if printf '%s' "$INFO_HLS" | grep -q '/media/hls/' \
     && ! printf '%s' "$INFO_HLS" | grep -qF "$SECRET" \
     && printf '%s' "$INFO_SNAP" | grep -q 'snapshot?token=' \
     && ! printf '%s' "$INFO_SNAP" | grep -qF "$SECRET"; then
    record media-urls-no-secret PASS "hls_url and snapshot_url carry scoped tokens"
  else
    record media-urls-no-secret FAIL "hls=[$INFO_HLS] snapshot=[$INFO_SNAP]"
  fi
else
  record media-info FAIL "GET /api/agents/$AGENT/media failed"
  record media-urls-no-secret FAIL "GET /api/agents/$AGENT/media failed"
fi

# ─────────────────────────── resources (informational) ──────────────────────

if [ -r "/proc/$SERVER_PID/stat" ]; then
  TICKS=$(getconf CLK_TCK 2>/dev/null || echo 100)
  T0=$(awk '{ print $14 + $15 }' "/proc/$SERVER_PID/stat")
  sleep 1
  T1=$(awk '{ print $14 + $15 }' "/proc/$SERVER_PID/stat")
  RSS_KB=$(awk '/^VmRSS:/ { print $2 }' "/proc/$SERVER_PID/status")
  CPU_PCT=$(awk -v a="$T0" -v b="$T1" -v t="$TICKS" \
    'BEGIN { printf "%.1f", (b - a) * 100 / t }')
  record_info resources INFO "RSS ${RSS_KB:-?} kB, CPU ${CPU_PCT}% (1 s, four publishers)"
else
  record_info resources UNKNOWN "server exited before sampling"
fi

# ───────────────────────────── graceful SIGTERM ─────────────────────────────

kill -TERM "$SERVER_PID" 2>/dev/null
START_NS=$(date +%s%N)
( sleep 5; kill -KILL "$SERVER_PID" 2>/dev/null ) &
KILLER=$!
wait "$SERVER_PID"
SERVER_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
ELAPSED_MS=$(( ($(date +%s%N) - START_NS) / 1000000 ))

if [ "$SERVER_RC" -eq 0 ]; then
  record sigterm PASS "exited 0 in ${ELAPSED_MS} ms"
else
  record sigterm FAIL "exit $SERVER_RC after ${ELAPSED_MS} ms (137 = had to kill)"
fi
SERVER_PID=""

# ─────────────────────────────── orphan check ───────────────────────────────

stop_pid "$PUB_PID"
PUB_PID=""
stop_pid "$PUB_PID_B"
PUB_PID_B=""
stop_pid "$PUB_PID_C"
PUB_PID_C=""
stop_pid "$PUB_PID_D"
PUB_PID_D=""
sleep 0.5
ORPHANS=$(pgrep -af "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
ORPHANS_B=$(pgrep -af "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT_B" 2>/dev/null || true)
ORPHANS_C=$(pgrep -af "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT_C" 2>/dev/null || true)
ORPHANS_D=$(pgrep -af "rtsp://127.0.0.1:$RTSP_PORT/live/$AGENT_D" 2>/dev/null || true)
if [ -z "$ORPHANS" ] && [ -z "$ORPHANS_B" ] && [ -z "$ORPHANS_C" ] && [ -z "$ORPHANS_D" ]; then
  record no-orphans PASS "no publisher ffmpeg left behind"
else
  printf 'orphans:\n%s\n%s\n%s\n%s\n' "$ORPHANS" "$ORPHANS_B" "$ORPHANS_C" "$ORPHANS_D" >>"$LOG"
  record no-orphans FAIL \
    "$(printf '%s\n%s\n%s\n%s' "$ORPHANS" "$ORPHANS_B" "$ORPHANS_C" "$ORPHANS_D" | head -n 1)"
fi

finish
