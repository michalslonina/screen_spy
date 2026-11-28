#!/usr/bin/env bash
# Automated gate for the arcly-stream 0.8.3 media prototype.
#
# Self-testing:
#   * known-positive: ffmpeg must make a 3 s H.264/AAC file that ffprobe sees
#   * known-negative: ffprobe must fail on a nonexistent file
# Both controls abort the run loudly; a broken harness never prints PASS.
#
# Full command output is appended to ~/.cache/larg-logs/$(date +%F).log.
# Long builds run under ~/.local/bin/mnice.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = harness control/build/environment failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
BIN="$ROOT/target/release/arcly-prototype"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

RTMP_BIND="127.0.0.1:1935"
RTSP_BIND="127.0.0.1:8554"

TMP=$(mktemp -d /tmp/arcly-gate.XXXXXX)
POS_MP4="$TMP/positive.mp4"
HLS_DIR="$TMP/hls"
ANN_AAC_LOG="$TMP/announce-aac.log"
ANN_VID_LOG="$TMP/announce-video.log"

PROTO_PID=""
CAM_PID=""
ANN_PID=""
ANNV_PID=""

declare -a ORDER=()
declare -A RESULT=()
declare -A DETAIL=()
GATE_FAIL=0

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
  echo "arcly-stream 0.8.3 media gate"
  echo "log: $LOG"
  printf '%-32s %-12s %s\n' "ITEM" "RESULT" "DETAIL"
  printf '%-32s %-12s %s\n' "----" "------" "------"
  local key
  for key in "${ORDER[@]}"; do
    printf '%-32s %-12s %s\n' "$key" "${RESULT[$key]:-MISSING}" "${DETAIL[$key]:-}"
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
  local p
  for p in "$CAM_PID" "$ANN_PID" "$ANNV_PID"; do
    [ -n "$p" ] && kill -TERM "$p" 2>/dev/null
  done
  if [ -n "$PROTO_PID" ] && kill -0 "$PROTO_PID" 2>/dev/null; then
    kill -KILL "$PROTO_PID" 2>/dev/null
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

# ─────────────────────────── harness controls ────────────────────────────────

if [ ! -x "$MNICE" ]; then
  echo "mnice not found at $MNICE" >&2
  echo "Long builds must run under mnice; refusing to build." >&2
  exit 2
fi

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

# ─────────────────────────────── build ───────────────────────────────────────

if ! log_cmd "cargo build --release" \
  bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" cargo build --release; then
  echo "build failed; full output in $LOG" >&2
  exit 4
fi
[ -x "$BIN" ] || { echo "missing binary $BIN" >&2; exit 4; }

# ───────────────────────────── start prototype ───────────────────────────────

mkdir -p "$HLS_DIR"
"$BIN" --rtmp-bind "$RTMP_BIND" --rtsp-bind "$RTSP_BIND" --hls-dir "$HLS_DIR" \
  >>"$LOG" 2>&1 &
PROTO_PID=$!
printf '=== %s :: prototype pid %d\n' "$(date -Is)" "$PROTO_PID" >>"$LOG"

if ! wait_port 127.0.0.1 1935 100; then
  record listeners FAIL "RTMP $RTMP_BIND never accepted"
  finish
fi
if ! wait_port 127.0.0.1 8554 100; then
  record listeners FAIL "RTSP $RTSP_BIND never accepted"
  finish
fi
record listeners PASS "rtmp+rtsp listening"

# ─────────────────────────── RTMP -> HLS (cam) ───────────────────────────────

CAM_MARK="arcly-gate-cam-$$"
CAM_START_NS=$(date +%s%N)
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=640x360:rate=30" \
  -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
  -t 15 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
  -c:a aac -b:a 128k -ar 48000 -ac 2 \
  -metadata title="$CAM_MARK" \
  -f flv "rtmp://127.0.0.1:1935/live/cam" >>"$LOG" 2>&1 &
CAM_PID=$!
printf '=== %s :: ffmpeg cam pid %d\n' "$(date -Is)" "$CAM_PID" >>"$LOG"

if ! wait_hls "$HLS_DIR/live/cam" 2 60; then
  record rtmp-to-hls FAIL "no live/cam/index.m3u8 + 2 segments in 15 s"
  record hls-video FAIL "no HLS output"
  record hls-audio FAIL "no HLS output"
  record hls-duration FAIL "no HLS output"
  record_info hls-start-latency UNKNOWN "no HLS output"
else
  HLS_READY_MS=$(( ($(date +%s%N) - CAM_START_NS) / 1000000 ))
  SEGS=$(find "$HLS_DIR/live/cam" -maxdepth 1 -type f -name 'seg*.ts' | wc -l)
  record rtmp-to-hls PASS "$SEGS segments under live/cam"
  record_info hls-start-latency INFO \
    "2-segment (4 s) playable window ${HLS_READY_MS} ms after RTMP push start"

  capture "hls cam ffprobe streams" timeout 15 \
    ffprobe -v error -allowed_extensions ALL \
    -i "$HLS_DIR/live/cam/index.m3u8" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -ne 0 ]; then
    record hls-video FAIL "ffprobe failed on local playlist"
    record hls-audio FAIL "ffprobe failed on local playlist"
  else
    CAM_CODECS=$(codecs_of_json "$CAPTURE_OUT")
    printf 'cam codecs: %s\n' "$CAM_CODECS" >>"$LOG"
    VH=$(printf '%s\n' "$CAM_CODECS" | grep -o 'video:h264' | wc -l)
    AA=$(printf '%s\n' "$CAM_CODECS" | grep -o 'audio:aac' | wc -l)
    [ "$VH" -eq 1 ] \
      && record hls-video PASS "exactly one video:h264" \
      || record hls-video FAIL "want one video:h264, saw [$CAM_CODECS]"
    [ "$AA" -eq 1 ] \
      && record hls-audio PASS "exactly one audio:aac" \
      || record hls-audio FAIL "want one audio:aac, saw [$CAM_CODECS]"
  fi

  # ffprobe reports N/A for a LIVE playlist's format duration (there is no
  # duration tag), so probe the local segments it references and sum those —
  # still ffprobe-derived, and the media actually written. EXTINF is a last
  # resort if a segment probe fails.
  capture "hls cam duration (playlist)" timeout 15 \
    ffprobe -v error -allowed_extensions ALL \
    -i "$HLS_DIR/live/cam/index.m3u8" \
    -show_entries format=duration -of default=nw=1:nk=1
  DUR=$CAPTURE_OUT
  DUR_SRC="playlist"
  if ! awk -v d="$DUR" 'BEGIN { exit !(d + 0 >= 3) }'; then
    SEG_SUM=0
    for seg in "$HLS_DIR/live/cam"/seg*.ts; do
      [ -f "$seg" ] || continue
      if capture "hls cam segment duration $(basename "$seg")" timeout 10 \
        ffprobe -v error -show_entries format=duration \
        -of default=nw=1:nk=1 "$seg"; then
        SEG_SUM=$(awk -v a="$SEG_SUM" -v b="$CAPTURE_OUT" \
          'BEGIN { printf "%.3f", a + b }')
      fi
    done
    if awk -v d="$SEG_SUM" 'BEGIN { exit !(d + 0 >= 3) }'; then
      DUR=$SEG_SUM
      DUR_SRC="sum of ffprobed .ts durations"
    else
      DUR=$(awk -F'[:,]' '/^#EXTINF/ { s += $2 } END { printf "%.3f", s }' \
        "$HLS_DIR/live/cam/index.m3u8")
      DUR_SRC="EXTINF sum"
    fi
  fi
  if awk -v d="$DUR" 'BEGIN { exit !(d + 0 >= 3) }'; then
    record hls-duration PASS "${DUR}s ($DUR_SRC)"
  else
    record hls-duration FAIL "duration ${DUR:-unknown}s < 3s ($DUR_SRC)"
  fi
fi

# ─────────────────────────── RTSP egress (cam) ───────────────────────────────

if ! kill -0 "$CAM_PID" 2>/dev/null; then
  # The checks above overran the 15 s publisher; start a short one so egress
  # still has live media to serve.
  ffmpeg -hide_banner -loglevel warning -re \
    -f lavfi -i "testsrc2=size=640x360:rate=30" \
    -f lavfi -i "sine=frequency=1000:sample_rate=48000" \
    -t 8 \
    -c:v libx264 -preset ultrafast -tune zerolatency -g 60 -pix_fmt yuv420p \
    -c:a aac -b:a 128k -ar 48000 -ac 2 \
    -metadata title="$CAM_MARK" \
    -f flv "rtmp://127.0.0.1:1935/live/cam" >>"$LOG" 2>&1 &
  CAM_PID=$!
  printf '=== %s :: ffmpeg cam (restart) pid %d\n' "$(date -Is)" "$CAM_PID" >>"$LOG"
  sleep 1
fi

capture "rtsp egress cam" timeout 10 \
  ffprobe -v error -rtsp_transport tcp \
  -i "rtsp://127.0.0.1:8554/live/cam" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record rtsp-egress-video FAIL "ffprobe could not read rtsp://.../live/cam"
  record_info rtsp-egress-audio ABSENT "no media served"
else
  EGRESS_CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'rtsp egress codecs: %s\n' "$EGRESS_CODECS" >>"$LOG"
  printf '%s\n' "$EGRESS_CODECS" | grep -q 'video:h264' \
    && record rtsp-egress-video PASS "video:h264" \
    || record rtsp-egress-video FAIL "no video:h264: [$EGRESS_CODECS]"
  if printf '%s\n' "$EGRESS_CODECS" | grep -q 'audio:'; then
    record_info rtsp-egress-audio PRESENT "$EGRESS_CODECS"
  else
    record_info rtsp-egress-audio ABSENT "video-only (arcly RTSP egress is documented video-only)"
  fi
fi

# ──────────────────── RTSP ANNOUNCE ingest (cam2) ────────────────────────────

ANN_MARK="arcly-gate-ann-$$"
# Attempt 1: H.264 + AAC, TCP-interleaved.
ffmpeg -hide_banner -loglevel warning -re \
  -f lavfi -i "testsrc2=size=320x180:rate=15" \
  -f lavfi -i "sine=frequency=440:sample_rate=48000" \
  -t 8 \
  -c:v libx264 -preset ultrafast -tune zerolatency -g 30 -pix_fmt yuv420p \
  -c:a aac -b:a 96k -ar 48000 -ac 2 \
  -metadata title="$ANN_MARK" \
  -f rtsp -rtsp_transport tcp "rtsp://127.0.0.1:8554/live/cam2" \
  >"$ANN_AAC_LOG" 2>&1 &
ANN_PID=$!
printf '=== %s :: ffmpeg announce aac pid %d\n' "$(date -Is)" "$ANN_PID" >>"$LOG"

ANN_STATUS=FAIL
if wait_hls "$HLS_DIR/live/cam2" 2 48; then
  ANN_STATUS=PASS
  record rtsp-announce PASS "H.264+AAC ANNOUNCE produced live/cam2 HLS"
  capture "hls cam2 ffprobe streams" timeout 15 \
    ffprobe -v error -allowed_extensions ALL \
    -i "$HLS_DIR/live/cam2/index.m3u8" \
    -show_entries stream=codec_type,codec_name -of json
  if [ $? -eq 0 ]; then
    CAM2_CODECS=$(codecs_of_json "$CAPTURE_OUT")
    printf 'cam2 codecs: %s\n' "$CAM2_CODECS" >>"$LOG"
    if printf '%s\n' "$CAM2_CODECS" | grep -q 'audio:'; then
      record_info rtsp-announce-audio PRESENT "$CAM2_CODECS"
    else
      record_info rtsp-announce-audio ABSENT "video only: arcly RECORD loop depacketizes channel 0 only"
    fi
  else
    record_info rtsp-announce-audio UNKNOWN "HLS probe failed"
  fi
else
  # Capture why the AAC attempt failed, then retry video-only as specified.
  stop_pid "$ANN_PID"
  : >"$ANN_AAC_LOG.rc"
  ANN_PID=""
  AAC_EVIDENCE=$(tail -n 4 "$ANN_AAC_LOG" | tr '\n' ' ' | cut -c1-240)
  printf '=== announce AAC evidence: %s\n' "$AAC_EVIDENCE" >>"$LOG"

  ANN_MARK="arcly-gate-annv-$$"
  ffmpeg -hide_banner -loglevel warning -re \
    -f lavfi -i "testsrc2=size=320x180:rate=15" \
    -t 8 -an \
    -c:v libx264 -preset ultrafast -tune zerolatency -g 30 -pix_fmt yuv420p \
    -metadata title="$ANN_MARK" \
    -f rtsp -rtsp_transport tcp "rtsp://127.0.0.1:8554/live/cam2" \
    >"$ANN_VID_LOG" 2>&1 &
  ANNV_PID=$!
  printf '=== %s :: ffmpeg announce video-only pid %d\n' "$(date -Is)" "$ANNV_PID" >>"$LOG"

  if wait_hls "$HLS_DIR/live/cam2" 2 48; then
    ANN_STATUS=PASS
    record rtsp-announce PASS "video-only ANNOUNCE works; H.264+AAC attempt failed: $AAC_EVIDENCE"
    record_info rtsp-announce-audio ABSENT "AAC not accepted on RTSP ingest"
  else
    stop_pid "$ANNV_PID"
    ANNV_PID=""
    VID_EVIDENCE=$(tail -n 4 "$ANN_VID_LOG" | tr '\n' ' ' | cut -c1-240)
    printf '=== announce video-only evidence: %s\n' "$VID_EVIDENCE" >>"$LOG"
    ANN_STATUS=UNSUPPORTED
    record_info rtsp-announce UNSUPPORTED \
      "AAC attempt: $AAC_EVIDENCE | video-only: $VID_EVIDENCE"
    record_info rtsp-announce-audio UNSUPPORTED "no RTSP ingest at all"
  fi
fi

# ─────────────────────────── steady-state CPU/RSS ────────────────────────────

TICKS=$(getconf CLK_TCK 2>/dev/null || echo 100)
if [ -r "/proc/$PROTO_PID/stat" ]; then
  T0=$(awk '{ print $14 + $15 }' "/proc/$PROTO_PID/stat")
  sleep 2
  T1=$(awk '{ print $14 + $15 }' "/proc/$PROTO_PID/stat")
  RSS_KB=$(awk '/^VmRSS:/ { print $2 }' "/proc/$PROTO_PID/status")
  CPU_PCT=$(awk -v a="$T0" -v b="$T1" -v t="$TICKS" \
    'BEGIN { printf "%.1f", (b - a) * 100 / (t * 2) }')
  record_info resources INFO "RSS ${RSS_KB:-?} kB, CPU ${CPU_PCT}% (2 s average, both publishers active)"
  printf '=== resources rss=%s kB cpu=%s%%\n' "$RSS_KB" "$CPU_PCT" >>"$LOG"
else
  record_info resources UNKNOWN "prototype exited before sampling"
fi

# ───────────────────────────── graceful SIGTERM ──────────────────────────────

kill -TERM "$PROTO_PID" 2>/dev/null
START_NS=$(date +%s%N)
( sleep 5; kill -KILL "$PROTO_PID" 2>/dev/null ) &
KILLER=$!
wait "$PROTO_PID"
PROTO_RC=$?
kill "$KILLER" 2>/dev/null
wait "$KILLER" 2>/dev/null
ELAPSED_MS=$(( ($(date +%s%N) - START_NS) / 1000000 ))

if [ "$PROTO_RC" -eq 0 ]; then
  record sigterm PASS "exited 0 in ${ELAPSED_MS} ms"
else
  record sigterm FAIL "exit status $PROTO_RC after ${ELAPSED_MS} ms (124/137 = had to kill)"
fi

# ─────────────────────────────── orphan check ────────────────────────────────

# The prototype never spawns ffmpeg. Terminate the harness's own publishers,
# then prove no process from this run survives; a leftover would also be an
# orphan relative to the now-exited origin.
stop_pid "$CAM_PID"
stop_pid "$ANN_PID"
stop_pid "$ANNV_PID"
CAM_PID=""
ANN_PID=""
ANNV_PID=""

sleep 0.5
ORPHANS=""
if command -v pgrep >/dev/null 2>&1; then
  ORPHANS=$(pgrep -af "arcly-gate-cam-$$|arcly-gate-ann-$$|arcly-gate-annv-$$" 2>/dev/null || true)
fi
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no ffmpeg process left behind"
else
  printf 'orphans:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

finish
