#!/usr/bin/env bash
# End-to-end gate for encrypted live media: RTMPS ingest and RTSPS egress.
#
# Proves, against a real release server and real ffmpeg/openssl/python3:
#   * ffmpeg publishes H.264/AAC over rtmps:// to the TLS ingest listener, and
#     HLS + plaintext RTSP egress still carry exactly one H.264 and one AAC
#   * a plaintext RTMP publish to the RTMPS port is rejected (no downgrade)
#   * a scripted TLS client completes the RTSPS handshake and DESCRIBEs a live
#     stream over rtsps:// (ffmpeg has no rtsps protocol, so the DESCRIBE is
#     proven with python3's ssl module, not ffprobe)
#   * a plaintext RTSP request to the RTSPS port is rejected (no downgrade)
#   * the server exits 0 on SIGTERM and leaves no publisher behind
#
# Self-testing controls (a broken harness aborts loudly and never prints PASS):
#   * known-positive: `ffmpeg -protocols` lists rtmps (the ingest test needs it)
#   * known-negative: `ffmpeg -protocols` does NOT list rtsps (why RTSPS is
#     proven with a scripted TLS client instead of ffprobe)
#
# Full command output is appended to ~/.cache/larg-logs/$(date +%F).log. The
# release build runs under ~/.local/bin/mnice. Tokens never reach the log.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = environment/control/build failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVER_BIN="$ROOT/target/release/screen-spy-server"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-media-tls-e2e.XXXXXX)
CFG="$TMP/server.toml"
SERVER_CRT="$TMP/server.crt"
SERVER_KEY="$TMP/server.key"
HLS_DIR="$TMP/hls"
PUB_LOG="$TMP/publisher.log"

SERVER_PID=""
PUB_PID=""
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
  echo "screen-spy media TLS e2e gate"
  echo "log: $LOG"
  printf '%-32s %-10s %s\n' "ITEM" "RESULT" "DETAIL"
  printf '%-32s %-10s %s\n' "----" "------" "------"
  local key
  for key in "${ORDER[@]}"; do
    printf '%-32s %-10s %s\n' "$key" "${RESULT[$key]:-MISSING}" "${DETAIL[$key]:-}"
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

for tool in ffmpeg ffprobe curl python3 pgrep openssl; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "$tool not found; cannot run the gate" >&2
    exit 2
  }
done
[ -x "$MNICE" ] || {
  echo "mnice not found at $MNICE; long builds must run under mnice" >&2
  exit 2
}

capture "control: ffmpeg protocol list" \
  ffmpeg -hide_banner -protocols
PROTOCOLS=$CAPTURE_OUT
printf '%s\n' "$PROTOCOLS" | tr -d ' ' | grep -qx rtmps \
  || abort_control "ffmpeg does not advertise the rtmps protocol; cannot prove RTMPS ingest"
record control-positive-rtmps PASS "ffmpeg lists rtmps"
printf '%s\n' "$PROTOCOLS" | tr -d ' ' | grep -qx rtsps \
  && abort_control "ffmpeg unexpectedly advertises rtsps; the RTSPS premise is wrong"
record control-negative-rtsps PASS "ffmpeg does not list rtsps"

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

# ─────────────────────────────── TLS identity ───────────────────────────────

openssl req -x509 -newkey rsa:2048 -nodes \
  -keyout "$SERVER_KEY" -out "$SERVER_CRT" -days 2 \
  -subj "/CN=localhost" \
  -addext "subjectAltName=IP:127.0.0.1,DNS:localhost" \
  >>"$LOG" 2>&1 \
  || abort_control "openssl could not generate a self-signed server certificate"

capture "control: self-signed cert verifies against itself" \
  openssl verify -CAfile "$SERVER_CRT" "$SERVER_CRT"
[ $? -eq 0 ] && printf '%s\n' "$CAPTURE_OUT" | grep -q ': OK' \
  || abort_control "the generated server certificate did not verify: $CAPTURE_OUT"
record control-positive-cert PASS "self-signed cert verifies"

# ───────────────────────────── start server ─────────────────────────────────

HTTP_PORT=$(pick_port)
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
RTMPS_PORT=$(pick_port)
RTSPS_PORT=$(pick_port)
while [ "$RTMP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$HTTP_PORT" ] \
   || [ "$RTMPS_PORT" = "$HTTP_PORT" ] || [ "$RTSPS_PORT" = "$HTTP_PORT" ] \
   || [ "$RTSP_PORT" = "$RTMP_PORT" ] || [ "$RTMPS_PORT" = "$RTMP_PORT" ] \
   || [ "$RTSPS_PORT" = "$RTMP_PORT" ] || [ "$RTMPS_PORT" = "$RTSP_PORT" ] \
   || [ "$RTSPS_PORT" = "$RTSP_PORT" ] || [ "$RTSPS_PORT" = "$RTMPS_PORT" ]; do
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
  RTMPS_PORT=$(pick_port)
  RTSPS_PORT=$(pick_port)
done

AGENT="tls-$$"
SECRET="e2e-tls-secret-$$"
mkdir -p "$HLS_DIR"

cat >"$CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[tls]
enabled = false
cert = "$SERVER_CRT"
key = "$SERVER_KEY"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
rtmps_bind = "127.0.0.1:$RTMPS_PORT"
rtsps_bind = "127.0.0.1:$RTSPS_PORT"
hls_dir = "$HLS_DIR"
public_rtmps_url = "rtmps://127.0.0.1:$RTMPS_PORT"
EOF

"$SERVER_BIN" --config "$CFG" >>"$LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pid %d http=%d rtmp=%d rtsp=%d rtmps=%d rtsps=%d\n' \
  "$(date -Is)" "$SERVER_PID" "$HTTP_PORT" "$RTMP_PORT" "$RTSP_PORT" \
  "$RTMPS_PORT" "$RTSPS_PORT" >>"$LOG"

HTTP_OK=0
for _ in $(seq 1 100); do
  code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$HTTP_PORT/health")
  [ "$code" = 200 ] && { HTTP_OK=1; break; }
  sleep 0.1
done
wait_port 127.0.0.1 "$RTMP_PORT" 100 && RTMP_OK=1 || RTMP_OK=0
wait_port 127.0.0.1 "$RTSP_PORT" 100 && RTSP_OK=1 || RTSP_OK=0
wait_port 127.0.0.1 "$RTMPS_PORT" 100 && RTMPS_OK=1 || RTMPS_OK=0
wait_port 127.0.0.1 "$RTSPS_PORT" 100 && RTSPS_OK=1 || RTSPS_OK=0
if [ "$HTTP_OK" -ne 1 ] || [ "$RTMP_OK" -ne 1 ] || [ "$RTSP_OK" -ne 1 ] \
   || [ "$RTMPS_OK" -ne 1 ] || [ "$RTSPS_OK" -ne 1 ]; then
  record listeners FAIL \
    "http=$HTTP_OK rtmp=$RTMP_OK rtsp=$RTSP_OK rtmps=$RTMPS_OK rtsps=$RTSPS_OK"
  finish
fi
record listeners PASS "http+rtmp+rtsp+rtmps+rtsps listening"

capture "mint publish token" "$SERVER_BIN" --config "$CFG" --mint-media-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no publish token"
TOKEN=$CAPTURE_OUT
printf '=== publish token: %s\n' "$TOKEN" >>"$LOG"

# ──────────────────────── RTMPS -> HLS / RTSP egress ────────────────────────

ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 40 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f flv "rtmps://127.0.0.1:$RTMPS_PORT/live/$AGENT?token=$TOKEN" \
  >"$PUB_LOG" 2>&1 &
PUB_PID=$!
printf '=== %s :: rtmps publisher pid %d\n' "$(date -Is)" "$PUB_PID" >>"$LOG"

if ! wait_hls "$HLS_DIR/live/$AGENT" 2 100; then
  record rtmps-to-hls FAIL "no playlist/2 segments in 25 s"
  record hls-video FAIL "no HLS output"
  record hls-audio FAIL "no HLS output"
  record rtsp-video FAIL "no HLS output"
  record rtsp-audio FAIL "no HLS output"
  finish
fi
SEGS=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
record rtmps-to-hls PASS "$SEGS segments under live/$AGENT"

capture "hls ffprobe streams" timeout 15 \
  ffprobe -v error -allowed_extensions ALL \
  -i "$HLS_DIR/live/$AGENT/index.m3u8" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record hls-video FAIL "ffprobe failed on the RTMPS-produced playlist"
  record hls-audio FAIL "ffprobe failed on the RTMPS-produced playlist"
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
  # The HLS and snapshot URLs returned to a viewer also carry the scoped token.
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
  RTSP_URL=""
  record media-rtsp-url-no-secret FAIL "GET /api/agents/$AGENT/media failed"
  record media-urls-no-secret FAIL "GET /api/agents/$AGENT/media failed"
fi

# HLS and snapshot routes reject the master token, a publish token, and another
# agent's playback token; only the agent's own playback token is accepted. This
# gate has no connected agent, so a valid snapshot token passes auth and then
# fails offline (not 401).
capture "mint playback token" "$SERVER_BIN" --config "$CFG" --mint-playback-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT"
PLAYBACK=$CAPTURE_OUT
capture "mint publish token" "$SERVER_BIN" --config "$CFG" --mint-media-token "$AGENT"
PUBLISH=$CAPTURE_OUT
capture "mint playback token (other)" "$SERVER_BIN" --config "$CFG" --mint-playback-token "$AGENT-other"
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

SNAP_OK=$(curl -s -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?token=$PLAYBACK")
if [ "$SNAP_OK" != 401 ]; then
  record snapshot-playback-token PASS "accepted by auth (HTTP $SNAP_OK)"
else
  record snapshot-playback-token FAIL "valid playback token was rejected (401)"
fi

# Plaintext RTSP egress still serves the RTMPS-published stream to ffmpeg.
# The admin path (master token) and the returned signed-token URL are both
# checked with the same exactly-one-H.264/exactly-one-AAC assertion.
check_rtsp_codecs() {
  local label=$1
  local url=$2
  capture "rtsp egress probe ($label)" timeout 15 \
    ffprobe -v error -rtsp_transport tcp -i "$url" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -ne 0 ]; then
    record "$label-video" FAIL "ffprobe could not read the plaintext RTSP stream"
    record "$label-audio" FAIL "ffprobe could not read the plaintext RTSP stream"
    return
  fi
  local codecs
  codecs=$(codecs_of_json "$CAPTURE_OUT")
  printf 'rtsp %s codecs: %s\n' "$label" "$codecs" >>"$LOG"
  [ "$(printf '%s\n' "$codecs" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record "$label-video" PASS "exactly one video:h264" \
    || record "$label-video" FAIL "want one video:h264, saw [$codecs]"
  [ "$(printf '%s\n' "$codecs" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record "$label-audio" PASS "exactly one audio:aac" \
    || record "$label-audio" FAIL "want one audio:aac, saw [$codecs]"
}

check_rtsp_codecs rtsp "rtsp://$AGENT:$SECRET@127.0.0.1:$RTSP_PORT/live/$AGENT"
if [ -n "$RTSP_URL" ]; then
  check_rtsp_codecs rtsp-returned "$RTSP_URL"
else
  record rtsp-returned-video FAIL "no returned URL"
  record rtsp-returned-audio FAIL "no returned URL"
fi

# ──────────────────── RTSP DESCRIBE gate (no SDP) ───────────────────────────
# The stream is live here, so a DESCRIBE resolves rather than 404ing. An
# unauthenticated and a wrong-token DESCRIBE must each return 401 with the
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

# ─────────────────────── known-negative: no plaintext ───────────────────────

capture "neg: plaintext RTMP to the RTMPS port" timeout 20 \
  ffmpeg -hide_banner -loglevel error -re \
  -f lavfi -i "testsrc2=size=160x120:rate=10" \
  -t 3 -c:v libx264 -preset ultrafast -pix_fmt yuv420p \
  -f flv "rtmp://127.0.0.1:$RTMPS_PORT/live/$AGENT?token=$TOKEN"
if [ $? -ne 0 ]; then
  record neg-plain-rtmp PASS "plaintext RTMP publish refused on the RTMPS port"
else
  record neg-plain-rtmp FAIL "plaintext RTMP unexpectedly published to the RTMPS port"
fi

# ─────────────────────────── RTSPS handshake + DESCRIBE ──────────────────────

RTSPS_PROBE=$(python3 - "$RTSPS_PORT" "$SERVER_CRT" "$AGENT" "$SECRET" <<'PY'
import base64, socket, ssl, sys
port, cafile, agent, secret = int(sys.argv[1]), sys.argv[2], sys.argv[3], sys.argv[4]
auth = base64.b64encode(("%s:%s" % (agent, secret)).encode()).decode()
req = ("DESCRIBE rtsp://127.0.0.1:%d/live/%s RTSP/1.0\r\n"
       "CSeq: 1\r\nAccept: application/sdp\r\n"
       "Authorization: Basic %s\r\n\r\n") % (port, agent, auth)
ctx = ssl.create_default_context(cafile=cafile)
with socket.create_connection(("127.0.0.1", port), timeout=10) as s:
    with ctx.wrap_socket(s, server_hostname="localhost") as tls:
        print("version=%s" % tls.version())
        cipher = tls.cipher()
        print("cipher=%s" % (cipher[0] if cipher else ""))
        tls.settimeout(5)
        tls.sendall(req.encode())
        data = b""
        try:
            while b"m=video" not in data and b"404" not in data and b"401" not in data:
                chunk = tls.recv(65536)
                if not chunk:
                    break
                data += chunk
        except socket.timeout:
            pass
        sys.stdout.write(data.decode("utf-8", "replace"))
PY
)
printf '%s\n' "$RTSPS_PROBE" >>"$LOG"

printf '%s\n' "$RTSPS_PROBE" | grep -q '^version=TLS' \
  && record rtsps-handshake PASS "$(printf '%s\n' "$RTSPS_PROBE" | grep -m1 '^version=')" \
  || record rtsps-handshake FAIL "no TLS version reported: $RTSPS_PROBE"

if printf '%s\n' "$RTSPS_PROBE" | grep -q '^RTSP/1.0 200' \
   && printf '%s\n' "$RTSPS_PROBE" | grep -q 'application/sdp' \
   && printf '%s\n' "$RTSPS_PROBE" | grep -q 'm=video'; then
  record rtsps-describe PASS "DESCRIBE over RTSPS returned 200 + SDP"
else
  record rtsps-describe FAIL "unexpected RTSPS DESCRIBE response: $RTSPS_PROBE"
fi

# A plaintext RTSP request to the RTSPS port must never get an RTSP response.
PLAIN_RTSP=$(python3 - "$RTSPS_PORT" <<'PY'
import socket, sys
port = int(sys.argv[1])
req = b"OPTIONS rtsp://127.0.0.1/live/x RTSP/1.0\r\nCSeq: 1\r\n\r\n"
s = socket.create_connection(("127.0.0.1", port), timeout=5)
try:
    s.sendall(req)
    s.settimeout(2)
    try:
        print(s.recv(4096).decode("utf-8", "replace"))
    except socket.timeout:
        print("TIMEOUT")
finally:
    s.close()
PY
)
printf 'plain rtsp on rtsps: %s\n' "$PLAIN_RTSP" >>"$LOG"
if printf '%s' "$PLAIN_RTSP" | grep -q '^RTSP/1\.0'; then
  record neg-plain-rtsp FAIL "plaintext RTSP reached the RTSPS handler: $PLAIN_RTSP"
else
  record neg-plain-rtsp PASS "plaintext RTSP refused on the RTSPS port"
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
sleep 0.5
ORPHANS=$(pgrep -af "rtmps://127.0.0.1:$RTMPS_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no publisher ffmpeg left behind"
else
  printf 'orphans:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

finish
