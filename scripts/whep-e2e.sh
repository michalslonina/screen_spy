#!/usr/bin/env bash
# End-to-end gate for optional WHEP (WebRTC) live playback.
#
# Self-testing:
#   * known-positive: the RTP analyzer selfcheck reproduces known numbers, and
#     a real str0m viewer receives decrypted H.264 RTP from a live ffmpeg
#     publisher
#   * known-negative: wrong/master/publish/other-agent tokens are 401 with no
#     SDP answer, a malformed offer is 400 with no answer, and a webrtc-disabled
#     plane reports 503 and no whep_url
# Any failed control aborts loudly; a broken harness never prints PASS.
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
PROBE="$ROOT/target/release/whep-probe"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-whep-e2e.XXXXXX)
CFG="$TMP/server.toml"
CFG_OFF="$TMP/server-disabled.toml"
HLS_DIR="$TMP/hls"
HLS_OFF="$TMP/hls-disabled"
PUB_LOG="$TMP/publisher.log"

SERVER_PID=""
SERVER_OFF_PID=""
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

finish() {
  echo
  echo "screen-spy WHEP e2e gate"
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
  [ -n "$PUB_PID" ] && stop_pid "$PUB_PID"
  if [ -n "$SERVER_PID" ] && kill -0 "$SERVER_PID" 2>/dev/null; then
    kill -KILL "$SERVER_PID" 2>/dev/null
  fi
  if [ -n "$SERVER_OFF_PID" ] && kill -0 "$SERVER_OFF_PID" 2>/dev/null; then
    kill -KILL "$SERVER_OFF_PID" 2>/dev/null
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

# capture <desc> <cmd...>: stdout into CAPTURE_OUT, stderr to the log. The
# command line is not echoed because WHEP URLs carry the playback token.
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

# capture_secret <desc> <cmd...>: like capture, but stdout is a credential and
# is never written to the log.
capture_secret() {
  local desc=$1
  shift
  printf '=== %s :: %s (output redacted)\n' "$(date -Is)" "$desc" >>"$LOG"
  CAPTURE_OUT=$("$@" 2>>"$LOG")
  local rc=$?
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

# probe_expect <label> <url> <offer> <status>
probe_expect() {
  local label=$1 url=$2 offer=$3 expect=$4 out rc
  out=$("$PROBE" probe --url "$url" --offer "$offer" --expect "$expect" 2>>"$LOG")
  rc=$?
  printf '%s\n' "$out" >>"$LOG"
  if [ "$rc" -eq 0 ] && printf '%s' "$out" | grep -q "PROBE status=$expect"; then
    record "$label" PASS "HTTP $expect, no SDP answer"
  else
    record "$label" FAIL "rc=$rc $(printf '%s' "$out" | tr '\n' ' ' | head -c 160)"
  fi
}

# ─────────────────────────── environment / controls ─────────────────────────

for tool in ffmpeg curl python3 pgrep; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "$tool not found; cannot run the gate" >&2
    exit 2
  }
done
[ -x "$MNICE" ] || {
  echo "mnice not found at $MNICE; long builds must run under mnice" >&2
  exit 2
}

# ─────────────────────────────── build ──────────────────────────────────────

if ! log_cmd "cargo build --release (webrtc)" \
  bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" \
  "$MNICE" cargo build --release \
  --features screen-spy-server/webrtc,screen-spy-tests/webrtc \
  -p screen-spy-server -p screen-spy-tests \
  --bin screen-spy-server --bin whep-probe; then
  echo "build failed; full output in $LOG" >&2
  exit 4
fi
[ -x "$BIN" ] || {
  echo "missing binary $BIN" >&2
  exit 4
}
[ -x "$PROBE" ] || {
  echo "missing binary $PROBE" >&2
  exit 4
}

# Analyzer selfcheck: known-positive and known-negative controls. If this does
# not reproduce its known numbers, nothing downstream is trustworthy.
if ! capture "control: analyzer selfcheck" "$PROBE" selfcheck; then
  abort_control "analyzer selfcheck failed: $CAPTURE_OUT"
fi
printf '%s\n' "$CAPTURE_OUT" | grep -q \
  'check analyzer-selfcheck PASS positive_frames=3 positive_packets=5 positive_nal=1,5,7,8' \
  || abort_control "analyzer selfcheck printed unexpected numbers: $CAPTURE_OUT"
printf '%s\n' "$CAPTURE_OUT" | grep -q '^RESULT PASS$' \
  || abort_control "analyzer selfcheck did not report RESULT PASS"
record control-analyzer PASS "3 frames / 5 packets / NAL 1,5,7,8"

# ───────────────────────────── start server ─────────────────────────────────

HTTP_PORT=$(pick_port)
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
while [ "$RTMP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$HTTP_PORT" ] \
   || [ "$RTSP_PORT" = "$RTMP_PORT" ]; do
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
done

AGENT="whep-$$"
AGENT_B="whep-b-$$"
SECRET="whep-e2e-secret-$$"
mkdir -p "$HLS_DIR"

cat >"$CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR"
public_base_url = "http://127.0.0.1:$HTTP_PORT"
webrtc_enabled = true
webrtc_bind_ip = "127.0.0.1"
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
if [ "$HTTP_OK" -ne 1 ] || [ "$RTMP_OK" -ne 1 ]; then
  record listeners FAIL "http=$HTTP_OK rtmp=$RTMP_OK"
  finish
fi
record listeners PASS "http+rtmp listening (webrtc enabled)"

capture_secret "mint publish token" "$BIN" --config "$CFG" --mint-media-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no publish token"
TOKEN=$CAPTURE_OUT

capture_secret "mint playback token (A)" "$BIN" --config "$CFG" --mint-playback-token "$AGENT"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT"
PLAYBACK_A=$CAPTURE_OUT

capture_secret "mint playback token (B)" "$BIN" --config "$CFG" --mint-playback-token "$AGENT_B"
[ -n "$CAPTURE_OUT" ] || abort_control "server printed no playback token for $AGENT_B"
PLAYBACK_B=$CAPTURE_OUT

WHEP_SIGNAL="http://127.0.0.1:$HTTP_PORT/media/whep/$AGENT"

# ─────────────────────── HTTP signaling known-negatives ─────────────────────

probe_expect whep-wrong-token "$WHEP_SIGNAL/not-the-token" real 401
probe_expect whep-master-token "$WHEP_SIGNAL/$SECRET" real 401
probe_expect whep-publish-token "$WHEP_SIGNAL/$TOKEN" real 401
probe_expect whep-other-agent \
  "http://127.0.0.1:$HTTP_PORT/media/whep/$AGENT/$PLAYBACK_B" real 401
probe_expect whep-malformed-offer "$WHEP_SIGNAL/$PLAYBACK_A" garbage 400

# PATCH/DELETE route negatives with a valid token: unknown session.
PATCH_NONE=$(curl -s -o /dev/null -w '%{http_code}' -X PATCH \
  -H 'content-type: application/trickle-ice-sdpfrag' \
  --data-binary 'a=candidate:1 1 udp 1 127.0.0.1 9 typ host' \
  "$WHEP_SIGNAL/$PLAYBACK_A/deadbeef")
[ "$PATCH_NONE" = 404 ] \
  && record whep-unknown-session PASS "PATCH unknown -> 404" \
  || record whep-unknown-session FAIL "PATCH unknown -> $PATCH_NONE"
DELETE_NONE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE \
  "$WHEP_SIGNAL/$PLAYBACK_A/deadbeef")
[ "$DELETE_NONE" = 404 ] \
  && record whep-delete-unknown PASS "DELETE unknown -> 404" \
  || record whep-delete-unknown FAIL "DELETE unknown -> $DELETE_NONE"

# ─────────────────────────── RTMP -> live stream ────────────────────────────

ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 75 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -f flv "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT?token=$TOKEN" \
  >"$PUB_LOG" 2>&1 &
PUB_PID=$!
printf '=== %s :: publisher pid %d\n' "$(date -Is)" "$PUB_PID" >>"$LOG"

if ! wait_hls "$HLS_DIR/live/$AGENT" 2 100; then
  record rtmp-to-hls FAIL "no playlist/2 segments in 25 s"
  record whep-view FAIL "no live stream"
  record whep-url FAIL "no live stream"
  finish
fi
SEGS=$(find "$HLS_DIR/live/$AGENT" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
record rtmp-to-hls PASS "$SEGS segments under live/$AGENT"

# ─────────────────────────── real str0m viewer ──────────────────────────────

out=$("$PROBE" view --url "$WHEP_SIGNAL/$PLAYBACK_A" --duration 5 2>>"$LOG")
view_rc=$?
printf '%s\n' "$out" >>"$LOG"
view_field() {
  printf '%s\n' "$out" | awk -v key="$1" '$1 == key { print $2; exit }'
}
FRAMES=$(view_field FRAMES)
SEQ_VIOLATIONS=$(view_field SEQ_VIOLATIONS)
NAL_TYPES=$(view_field NAL_TYPES)
PATCH_STATUS=$(view_field PATCH_STATUS)
DELETE_STATUS=$(view_field DELETE_STATUS)
FIRST_RTP_MS=$(view_field FIRST_RTP_MS)
FPS=$(view_field FPS)

if [ "$view_rc" -eq 0 ] && printf '%s\n' "$out" | grep -q '^RESULT PASS$'; then
  record whep-view PASS "cold start, first RTP ${FIRST_RTP_MS} ms"
else
  record whep-view FAIL "rc=$view_rc $(printf '%s' "$out" | tr '\n' ' ' | head -c 200)"
fi
[ "${FRAMES:-0}" -ge 30 ] 2>/dev/null \
  && record whep-frames PASS "$FRAMES frames in 5 s (${FPS:-?} fps)" \
  || record whep-frames FAIL "want >= 30 frames, got ${FRAMES:-none}"
if printf '%s' "$NAL_TYPES" | grep -q '1' \
   && printf '%s' "$NAL_TYPES" | grep -q '5' \
   && printf '%s' "$NAL_TYPES" | grep -q '7' \
   && printf '%s' "$NAL_TYPES" | grep -q '8'; then
  record whep-nal PASS "NAL types $NAL_TYPES"
else
  record whep-nal FAIL "want NAL 1/5/7/8, got ${NAL_TYPES:-none}"
fi
[ "${SEQ_VIOLATIONS:-1}" = 0 ] \
  && record whep-seq PASS "0 sequence violations" \
  || record whep-seq FAIL "seq violations=${SEQ_VIOLATIONS:-unknown}"
[ "$PATCH_STATUS" = 200 ] \
  && record whep-trickle PASS "PATCH -> 200" \
  || record whep-trickle FAIL "PATCH -> ${PATCH_STATUS:-none}"
[ "$DELETE_STATUS" = 200 ] \
  && record whep-delete PASS "DELETE -> 200" \
  || record whep-delete FAIL "DELETE -> ${DELETE_STATUS:-none}"

# ─────────────────── media info whep_url carries a scoped token ─────────────

INFO=$(curl -s "http://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media?token=$SECRET")
printf 'media info fetched (contents not logged: they carry scoped tokens)\n' >>"$LOG"
WHEP_URL=$(printf '%s' "$INFO" | python3 -c '
import json, sys
try:
    print(json.load(sys.stdin).get("whep_url") or "")
except Exception:
    print("")
')
if [ -n "$WHEP_URL" ] \
   && printf '%s' "$WHEP_URL" | grep -q "^http://127.0.0.1:$HTTP_PORT/media/whep/$AGENT/" \
   && ! printf '%s' "$WHEP_URL" | grep -q "$SECRET"; then
  record whep-url PASS "scoped token in path, master absent"
else
  record whep-url FAIL "unexpected whep_url shape"
fi

# Prove the returned URL is usable end to end with the same viewer.
out=$("$PROBE" view --url "$WHEP_URL" --duration 3 2>>"$LOG")
url_rc=$?
printf '%s\n' "$out" >>"$LOG"
FRAMES_URL=$(printf '%s\n' "$out" | awk '$1 == "FRAMES" { print $2; exit }')
if [ "$url_rc" -eq 0 ] && printf '%s\n' "$out" | grep -q '^RESULT PASS$' \
   && [ "${FRAMES_URL:-0}" -ge 30 ] 2>/dev/null; then
  record whep-url-view PASS "$FRAMES_URL frames via returned whep_url"
else
  record whep-url-view FAIL "rc=$url_rc frames=${FRAMES_URL:-none}"
fi

# ───────────────────────── graceful SIGTERM ─────────────────────────────────

kill -TERM "$SERVER_PID" 2>/dev/null
START_NS=$(date +%s%N)
( sleep 5; kill -KILL "$SERVER_PID" 2>/dev/null ) &
KILLER=$!
wait "$SERVER_PID"
SERVER_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
ELAPSED_MS=$(( ($(date +%s%N) - START_NS) / 1000000 ))
[ "$SERVER_RC" -eq 0 ] \
  && record sigterm PASS "exited 0 in ${ELAPSED_MS} ms" \
  || record sigterm FAIL "exit $SERVER_RC after ${ELAPSED_MS} ms"
SERVER_PID=""

stop_pid "$PUB_PID"
PUB_PID=""

# ─────────────────────── webrtc-disabled known-negative ─────────────────────

HTTP_OFF=$(pick_port)
RTMP_OFF=$(pick_port)
while [ "$RTMP_OFF" = "$HTTP_OFF" ]; do
  RTMP_OFF=$(pick_port)
done
mkdir -p "$HLS_OFF"
cat >"$CFG_OFF" <<EOF
bind = "127.0.0.1:$HTTP_OFF"
token = "$SECRET"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_OFF"
rtsp_bind = "127.0.0.1:0"
hls_dir = "$HLS_OFF"
EOF

"$BIN" --config "$CFG_OFF" >>"$LOG" 2>&1 &
SERVER_OFF_PID=$!
OFF_OK=0
for _ in $(seq 1 100); do
  code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$HTTP_OFF/health")
  [ "$code" = 200 ] && { OFF_OK=1; break; }
  sleep 0.1
done
if [ "$OFF_OK" -ne 1 ]; then
  record disabled-listeners FAIL "server with webrtc disabled did not start"
else
  INFO_OFF=$(curl -s "http://127.0.0.1:$HTTP_OFF/api/agents/$AGENT/media?token=$SECRET")
  printf 'media info (webrtc off) fetched (contents not logged)\n' >>"$LOG"
  HAS_OFF=$(printf '%s' "$INFO_OFF" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    print("parse-error"); sys.exit(0)
print("yes" if d.get("whep_url") else "no")
')
  [ "$HAS_OFF" = no ] \
    && record disabled-whep-url PASS "whep_url absent when [media].webrtc_enabled = false" \
    || record disabled-whep-url FAIL "whep_url present/parse error: $HAS_OFF"
  probe_expect whep-disabled-offer \
    "http://127.0.0.1:$HTTP_OFF/media/whep/$AGENT/$PLAYBACK_A" real 503
fi

kill -TERM "$SERVER_OFF_PID" 2>/dev/null
wait "$SERVER_OFF_PID"
SERVER_OFF_RC=$?
SERVER_OFF_PID=""
[ "$SERVER_OFF_RC" -eq 0 ] \
  && record sigterm-disabled PASS "exited 0" \
  || record sigterm-disabled FAIL "exit $SERVER_OFF_RC"

# ─────────────────────────────── orphan check ───────────────────────────────

sleep 0.5
ORPHANS=$(pgrep -af "rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
ORPHANS_OFF=$(pgrep -af "$CFG_OFF" 2>/dev/null || true)
ORPHANS_ON=$(pgrep -af "$CFG" 2>/dev/null || true)
if [ -z "$ORPHANS" ] && [ -z "$ORPHANS_OFF" ] && [ -z "$ORPHANS_ON" ]; then
  record no-orphans PASS "no publisher ffmpeg or server left behind"
else
  printf 'orphans:\n%s\n%s\n%s\n' "$ORPHANS" "$ORPHANS_OFF" "$ORPHANS_ON" >>"$LOG"
  record no-orphans FAIL \
    "$(printf '%s\n%s\n%s' "$ORPHANS" "$ORPHANS_OFF" "$ORPHANS_ON" | head -n 1)"
fi

finish
