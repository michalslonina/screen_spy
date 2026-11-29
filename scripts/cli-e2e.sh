#!/usr/bin/env bash
# End-to-end gate for the screen-spy CLI (phase 11a).
#
# Starts a real server with a temporary token, then drives the release
# `screen-spy` binary: health, wrong-token 401, `init` config, a synthetic
# agent, `agents --json`, `snapshot` (valid JPEG), media start -> HLS ->
# media info -> media stop, clean SIGTERM, and no orphan publisher.
#
# Self-testing controls: a known-positive JPEG that the gate's magic/ffprobe
# checks must accept, and a known-negative text file they must reject. A broken
# harness aborts loudly and never prints PASS.
#
# Full output is appended to ~/.cache/larg-logs/$(date +%F).log. The release
# build runs under ~/.local/bin/mnice. Tokens are never written to the log.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = environment/control/build failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVER_BIN="$ROOT/target/release/screen-spy-server"
AGENT_BIN="$ROOT/target/release/screen-spy-agent"
CLI_BIN="$ROOT/target/release/screen-spy"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-cli-e2e.XXXXXX)
SERVER_CFG="$TMP/server.toml"
AGENT_CFG="$TMP/agent.toml"
HLS_DIR="$TMP/hls"
AGENT_DATA="$TMP/agent-data"
XDG_CONFIG="$TMP/xdg"
CLI_CFG="$XDG_CONFIG/screen-spy/cli.toml"
SNAP="$TMP/snapshot.jpg"
POS_JPG="$TMP/positive.jpg"
NEG_FILE="$TMP/not-a-jpeg.txt"
SERVER_LOG="$TMP/server.out"
AGENT_LOG="$TMP/agent.out"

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

finish() {
  echo
  echo "screen-spy CLI e2e gate"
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

# Capture stdout (stderr to the log) without logging the command line, so a
# token passed as an argument never reaches the log.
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

pick_port() {
  python3 -c 'import socket
s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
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

jpeg_magic() {
  python3 -c 'import sys
try:
    data = open(sys.argv[1], "rb").read(2)
except OSError:
    sys.exit(1)
sys.exit(0 if data == b"\xff\xd8" else 1)' "$1"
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

agent_online() {
  local body
  body=$("$CLI_BIN" --config "$CLI_CFG" --json agents 2>>"$LOG") || return 1
  printf '%s' "$body" | AGENT="$AGENT" python3 -c '
import json, os, sys
try:
    agents = json.load(sys.stdin)
except Exception:
    sys.exit(1)
print("yes" if any(a.get("agent_id") == os.environ["AGENT"] for a in agents) else "no")
' | grep -qx yes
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

for tool in ffmpeg ffprobe python3 pgrep curl; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "$tool not found; cannot run the gate" >&2
    exit 2
  }
done
[ -x "$MNICE" ] || {
  echo "mnice not found at $MNICE; long builds must run under mnice" >&2
  exit 2
}

capture "control: generate known-positive JPEG" \
  ffmpeg -hide_banner -loglevel error -y \
  -f lavfi -i "testsrc2=size=32x32:rate=1" -frames:v 1 "$POS_JPG" \
  || abort_control "ffmpeg could not generate the known-positive JPEG"
POS_CODEC=$(ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$POS_JPG" 2>>"$LOG")
[ "$POS_CODEC" = mjpeg ] \
  || abort_control "known-positive JPEG did not ffprobe as mjpeg: [$POS_CODEC]"
jpeg_magic "$POS_JPG" \
  || abort_control "known-positive JPEG failed the magic check"
record control-positive PASS "mjpeg magic+ffprobe"

printf 'this is definitely not a jpeg\n' >"$NEG_FILE"
if jpeg_magic "$NEG_FILE"; then
  abort_control "magic check accepted a text file as JPEG"
fi
record control-negative PASS "text file rejected"

# ─────────────────────────────── build ──────────────────────────────────────

if ! log_cmd "cargo build --release" \
  bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" cargo build --release; then
  echo "build failed; full output in $LOG" >&2
  exit 4
fi
for bin in "$SERVER_BIN" "$AGENT_BIN" "$CLI_BIN"; do
  [ -x "$bin" ] || {
    echo "missing binary $bin" >&2
    exit 4
  }
done

# ───────────────────────────── start server ─────────────────────────────────

HTTP_PORT=$(pick_port)
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
while [ "$RTMP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$HTTP_PORT" ] \
   || [ "$RTSP_PORT" = "$RTMP_PORT" ]; do
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
done

AGENT="cli-agent-$$"
SECRET="cli-e2e-secret-$$"
mkdir -p "$HLS_DIR" "$AGENT_DATA" "$XDG_CONFIG"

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
  "$CLI_BIN" --server "http://127.0.0.1:$HTTP_PORT" health >/dev/null 2>>"$LOG" && {
    HTTP_OK=1
    break
  }
  sleep 0.1
done
[ "$HTTP_OK" -eq 1 ] || {
  record server-listeners FAIL "HTTP health never became available"
  finish
}
record server-listeners PASS "HTTP health"

# ─────────────────────────────── CLI checks ─────────────────────────────────

# `init` writes a config that works without further flags.
if capture "cli init" "$CLI_BIN" --config "$CLI_CFG" --server \
  "http://127.0.0.1:$HTTP_PORT" --token "$SECRET" init; then
  if [ -f "$CLI_CFG" ] \
     && capture "cli init health" "$CLI_BIN" --config "$CLI_CFG" health \
     && capture "cli init agents" "$CLI_BIN" --config "$CLI_CFG" --json agents; then
    record init-config PASS "wrote $CLI_CFG and it works"
  else
    record init-config FAIL "config written but health/agents failed"
  fi
else
  record init-config FAIL "init exited nonzero"
fi

# init refuses to clobber without --force.
if "$CLI_BIN" --config "$CLI_CFG" --token "$SECRET" init >/dev/null 2>>"$LOG"; then
  record init-refuses-overwrite FAIL "second init succeeded without --force"
else
  record init-refuses-overwrite PASS "refused without --force"
fi

# A wrong token exits nonzero and says unauthorized.
"$CLI_BIN" --config "$CLI_CFG" --token "definitely-wrong" agents \
  >"$TMP/wrong.out" 2>"$TMP/wrong.err"
WRONG_RC=$?
printf '=== wrong-token stderr ===\n' >>"$LOG"
cat "$TMP/wrong.err" >>"$LOG"
if [ "$WRONG_RC" -ne 0 ] && grep -qi 'unauthorized\|401' "$TMP/wrong.err"; then
  record wrong-token PASS "exit $WRONG_RC, unauthorized message"
else
  record wrong-token FAIL "exit $WRONG_RC; stderr: $(head -n 1 "$TMP/wrong.err")"
fi

# keygen writes a 0600 key and a certificate in the config dir.
export XDG_CONFIG_HOME="$XDG_CONFIG"
if capture "cli keygen" "$CLI_BIN" keygen --name e2e; then
  KEY="$XDG_CONFIG/screen-spy/e2e.key"
  CRT="$XDG_CONFIG/screen-spy/e2e.crt"
  MODE=$(stat -c '%a' "$KEY" 2>/dev/null || echo missing)
  if [ -f "$KEY" ] && [ -f "$CRT" ] && [ "$MODE" = 600 ] \
     && ! printf '%s' "$CAPTURE_OUT" | grep -q 'PRIVATE KEY'; then
    record keygen PASS "key 0600, cert present, no key printed"
  else
    record keygen FAIL "key=$KEY cert=$CRT mode=$MODE"
  fi
else
  record keygen FAIL "keygen exited nonzero"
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
  record agent-online FAIL "agent did not appear in agents --json"
  finish
fi
record agent-online PASS "agent visible through CLI"

# Snapshot: valid JPEG on disk with reported dimensions.
if capture "cli snapshot" "$CLI_BIN" --config "$CLI_CFG" snapshot "$AGENT" \
   --max-width 320 -o "$SNAP"; then
  SNAP_DETAIL=$CAPTURE_OUT
  SNAP_CODEC=$(ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$SNAP" 2>>"$LOG")
  if jpeg_magic "$SNAP" && [ "$SNAP_CODEC" = mjpeg ] \
     && printf '%s' "$SNAP_DETAIL" | grep -Eq '[0-9]+x[0-9]+'; then
    record snapshot PASS "$SNAP_DETAIL"
  else
    record snapshot FAIL "magic/codec/dimensions: [$SNAP_DETAIL] codec=[$SNAP_CODEC]"
  fi
else
  record snapshot FAIL "snapshot command exited nonzero"
fi

# ─────────────────────────── media start -> HLS ─────────────────────────────

if capture "cli media start" "$CLI_BIN" --config "$CLI_CFG" media start "$AGENT"; then
  START_ACTIVE=$(json_field "$CAPTURE_OUT" data.media.active)
  if [ "$START_ACTIVE" = true ]; then
    record media-start PASS "reported active"
  else
    record media-start FAIL "unexpected response: $CAPTURE_OUT"
    record hls-output FAIL "no start"
    finish
  fi
else
  record media-start FAIL "media start exited nonzero"
  record hls-output FAIL "no start"
  finish
fi

if wait_hls "$HLS_DIR/live/$AGENT" 2 240; then
  SEGS=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
  record hls-output PASS "$SEGS segments"
else
  record hls-output FAIL "no playlist/2 segments in 60 s"
fi

# media info reports HLS/RTSP URLs and the audio capability flags.
if capture "cli media info" "$CLI_BIN" --config "$CLI_CFG" media info "$AGENT"; then
  INFO=$CAPTURE_OUT
  HLS_URL=$(json_field "$INFO" hls_url)
  RTSP_URL=$(json_field "$INFO" rtsp_url)
  HLS_AUDIO=$(json_field "$INFO" audio.hls)
  RTSP_AUDIO=$(json_field "$INFO" audio.rtsp)
  INFO_ACTIVE=$(json_field "$INFO" media_status.active)
  if printf '%s' "$HLS_URL" | grep -q '/media/hls/' \
     && printf '%s' "$RTSP_URL" | grep -q '^rtsp://' \
     && [ "$HLS_AUDIO" = true ] && [ "$RTSP_AUDIO" = true ] \
     && [ "$INFO_ACTIVE" = true ]; then
    record media-info PASS "HLS+RTSP, audio hls=true rtsp=true, active"
  else
    record media-info FAIL "hls=[$HLS_URL] rtsp=[$RTSP_URL] audio=[$HLS_AUDIO/$RTSP_AUDIO] active=[$INFO_ACTIVE]"
  fi
else
  record media-info FAIL "media info exited nonzero"
fi

# The returned RTSP URL carries an agent-scoped token, never the master secret,
# and must play while the agent is still publishing.
if printf '%s' "$RTSP_URL" | grep -q '^rtsp://' \
   && ! printf '%s' "$RTSP_URL" | grep -qF "$SECRET"; then
  record media-rtsp-url-no-secret PASS "rtsp_url carries an agent-scoped token"
else
  record media-rtsp-url-no-secret FAIL "rtsp_url=[$RTSP_URL]"
fi

# The HLS and snapshot URLs returned to a viewer also carry the scoped token.
INFO_SNAP=$(json_field "$INFO" snapshot_url)
if printf '%s' "$HLS_URL" | grep -q '/media/hls/' \
   && ! printf '%s' "$HLS_URL" | grep -qF "$SECRET" \
   && printf '%s' "$INFO_SNAP" | grep -q 'snapshot?token=' \
   && ! printf '%s' "$INFO_SNAP" | grep -qF "$SECRET"; then
  record media-urls-no-secret PASS "hls_url and snapshot_url carry scoped tokens"
else
  record media-urls-no-secret FAIL "hls=[$HLS_URL] snapshot=[$INFO_SNAP]"
fi

# HLS and snapshot routes reject the master token, a publish token, and another
# agent's playback token; only the agent's own playback token is accepted.
capture "mint playback token" "$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT"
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

SNAP_OK_FILE="$TMP/playback-snapshot.jpg"
SNAP_OK_CODE=$(curl -s -o "$SNAP_OK_FILE" -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?token=$PLAYBACK")
if [ "$SNAP_OK_CODE" = 200 ] && jpeg_magic "$SNAP_OK_FILE"; then
  record snapshot-playback-token PASS "HTTP 200 JPEG"
else
  record snapshot-playback-token FAIL "HTTP $SNAP_OK_CODE or not a JPEG"
fi

capture "cli media rtsp ffprobe" timeout 15 \
  ffprobe -v error -rtsp_transport tcp -i "$RTSP_URL" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record rtsp-video FAIL "ffprobe could not read the returned RTSP URL"
  record rtsp-audio FAIL "ffprobe could not read the returned RTSP URL"
else
  CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'returned rtsp codecs: %s\n' "$CODECS" >>"$LOG"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record rtsp-video PASS "exactly one video:h264" \
    || record rtsp-video FAIL "want one video:h264, saw [$CODECS]"
  [ "$(printf '%s\n' "$CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record rtsp-audio PASS "exactly one audio:aac" \
    || record rtsp-audio FAIL "want one audio:aac, saw [$CODECS]"
fi

# ─────────────────────── RTSP DESCRIBE gate (no SDP) ────────────────────────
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

# ─────────────────────────────── media stop ─────────────────────────────────

if capture "cli media stop" "$CLI_BIN" --config "$CLI_CFG" media stop "$AGENT"; then
  STOP_ACTIVE=$(json_field "$CAPTURE_OUT" data.media.active)
  if [ "$STOP_ACTIVE" = false ]; then
    record media-stop PASS "reported inactive"
  else
    record media-stop FAIL "unexpected response: $CAPTURE_OUT"
  fi
else
  record media-stop FAIL "media stop exited nonzero"
fi

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no publisher ffmpeg after stop"
else
  printf 'orphans after stop:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

# ───────────────────────────── graceful SIGTERM ─────────────────────────────

kill -TERM "$AGENT_PID" 2>/dev/null
( sleep 5; kill -KILL "$AGENT_PID" 2>/dev/null ) &
KILLER=$!
wait "$AGENT_PID"
AGENT_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
[ "$AGENT_RC" -eq 0 ] \
  && record sigterm-agent PASS "exited 0" \
  || record sigterm-agent FAIL "exit $AGENT_RC (137 = had to kill)"
AGENT_PID=""

kill -TERM "$SERVER_PID" 2>/dev/null
( sleep 5; kill -KILL "$SERVER_PID" 2>/dev/null ) &
KILLER=$!
wait "$SERVER_PID"
SERVER_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
[ "$SERVER_RC" -eq 0 ] \
  && record sigterm-server PASS "exited 0" \
  || record sigterm-server FAIL "exit $SERVER_RC (137 = had to kill)"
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
