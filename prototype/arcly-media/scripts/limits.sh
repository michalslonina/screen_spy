#!/usr/bin/env bash
# Limits gate for the vendored arcly-stream fork.
#
# Reproduces, with known-positive and known-negative controls:
#   L1  RTSP ingest audio is not published to HLS
#   L2  AacPacketizer silently drops AAC AUs larger than 8191 bytes
#   L3  HLS segment numbering restarts at 0 on publisher reconnect
#
# Every assertion is checked against the CURRENT vendored source at
# vendor/arcly-stream (path dependency). Exit status is nonzero if a control
# or any asserted behaviour does not hold. Full output is appended to
# ~/.cache/larg-logs/$(date +%F).log and kept in $WORK/gate.log.
#
# Usage: ~/.local/bin/mnice prototype/arcly-media/scripts/limits.sh
# Env:   KEEP=1   keep the work directory
#        WORKDIR=...  reuse a fixed work directory (not cleaned)

set -uo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
ROOT=$(cd "$HERE/.." && pwd)
SRC="$ROOT/../../vendor/arcly-stream/src"
CRATES="$ROOT/../../crates"
BIN="$ROOT/target/release"
STAMP=$(date +%s)
WORK=${WORKDIR:-/home/af1n/.cache/ss-tmp/limits-gate-$STAMP}
LOGDIR=~/.cache/larg-logs
LOG="$LOGDIR/$(date +%F).log"
mkdir -p "$WORK" "$LOGDIR" "$WORK/hls"

export TMPDIR=${TMPDIR:-/home/af1n/.cache/ss-tmp}
mkdir -p "$TMPDIR"

# All output (including ffmpeg/ffprobe stderr) goes to the console and the log.
exec > >(tee -a "$LOG") 2>&1

FAILS=0
checks=0
fail() { FAILS=$((FAILS + 1)); echo "FAIL $*"; }
pass() { checks=$((checks + 1)); echo "PASS $*"; }
check() { # check <description> <command...>
    local desc=$1; shift
    if "$@"; then pass "$desc"; else fail "$desc"; fi
}
note() { echo "    $*"; }

cleanup() {
    local rc=$?
    local p
    for p in ${PUB_PID:-} ${PROTO_PID:-}; do
        [ -n "$p" ] || continue
        kill -TERM "$p" 2>/dev/null || true
        for _ in $(seq 1 30); do
            kill -0 "$p" 2>/dev/null || break
            sleep 0.1
        done
        kill -KILL "$p" 2>/dev/null || true
        wait "$p" 2>/dev/null || true
    done
    if [ "${KEEP:-0}" = "1" ] || [ "$rc" -ne 0 ]; then
        echo "workdir kept: $WORK"
    else
        rm -rf "$WORK"
    fi
}
trap cleanup EXIT

pick_port() {
    python3 -c 'import socket
s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()'
}

wait_port() { # host port timeout_s
    local host=$1
    local port=$2
    local secs=$3
    local i
    local n=$((secs * 10))
    for ((i = 0; i < n; i++)); do
        if (exec 3<>"/dev/tcp/$host/$port") 2>/dev/null; then return 0; fi
        sleep 0.1
    done
    return 1
}

wait_for() { # pattern file timeout_s label
    local pat=$1
    local file=$2
    local secs=$3
    local label=$4
    local i
    local n=$((secs * 10))
    for ((i = 0; i < n; i++)); do
        if [ -f "$file" ] && grep -q -- "$pat" "$file"; then return 0; fi
        sleep 0.1
    done
    echo "    timeout waiting for $label: '$pat' in $file"
    return 1
}

list_codecs() {
    ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$1" 2>/dev/null |
        tr ',\n' '  '
}
has_codec() { # file codec
    list_codecs "$1" | tr ' ' '\n' | grep -qx -- "$2"
}
dir_max_seg() { # dir -> highest N among segN.ts files on disk
    ls "$1"/seg*.ts 2>/dev/null | sed -n 's/.*\/seg\([0-9][0-9]*\)\.ts$/\1/p' |
        sort -n | tail -1
}
playlist_max_seg() { # playlist -> highest segN.ts the playlist references
    sed -n 's/^seg\([0-9][0-9]*\)\.ts$/\1/p' "$1" | sort -n | tail -1
}
media_seq() { sed -n 's/^#EXT-X-MEDIA-SEQUENCE:\([0-9][0-9]*\).*$/\1/p' "$1" | head -1; }
log_has() { sed 's/\x1b\[[0-9;]*m//g' "$1" | grep -q -- "$2"; }

# ── 0. Build under mnice ────────────────────────────────────────────────────
echo "=== build ==="
if ! (cd "$ROOT" && ~/.local/bin/mnice cargo build --release --bins --manifest-path Cargo.toml); then
    echo "GATE=FAIL (build failed)"
    exit 1
fi
check "both gate binaries exist" test -x "$BIN/aac-limits" -a -x "$BIN/rtsp_pub"

# ── 1. Harness controls ─────────────────────────────────────────────────────
echo "=== controls ==="
ffmpeg -hide_banner -loglevel error \
    -f lavfi -i testsrc2=size=320x180:rate=15 -f lavfi -i sine=frequency=440:sample_rate=48000 \
    -t 2 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -ar 48000 -ac 2 \
    -f matroska "$WORK/control.mkv" -y
CTRL_RC=$?
check "known-positive: ffmpeg produced a sample (rc=$CTRL_RC)" test "$CTRL_RC" -eq 0
check "known-positive: ffprobe sees h264 in the sample" has_codec "$WORK/control.mkv" h264
check "known-positive: ffprobe sees aac in the sample" has_codec "$WORK/control.mkv" aac

if ffprobe -v error -show_entries stream=codec_name -of csv=p=0 "$WORK/does-not-exist.mkv" >/dev/null 2>&1; then
    fail "known-negative: ffprobe must fail on a missing file"
else
    pass "known-negative: ffprobe fails on a missing file"
fi

ffmpeg -hide_banner -loglevel error \
    -f lavfi -i testsrc2=size=320x180:rate=15 -f lavfi -i sine=frequency=440:sample_rate=48000 \
    -t 1 -c:v libx264 -preset ultrafast -pix_fmt yuv420p -c:a aac -ar 48000 -ac 2 \
    -f mpegts "$WORK/control.ts" -y
check "known-positive: TS probe path sees h264" has_codec "$WORK/control.ts" h264
check "known-positive: TS probe path sees aac" has_codec "$WORK/control.ts" aac

# ── 2. Limit 2: AAC AU size (self-contained binary) ─────────────────────────
echo "=== L2: oversized AAC AUs ==="
"$BIN/aac-limits" >"$WORK/aac.txt" 2>&1
AAC_RC=$?
check "aac-limits exits 0 (rc=$AAC_RC)" test "$AAC_RC" -eq 0
check "aac-limits reports AAC_LIMITS=PASS" grep -qx 'AAC_LIMITS=PASS' "$WORK/aac.txt"
check "MAX_AAC_AU_SIZE is 8191" grep -qx 'MAX_AAC_AU_SIZE=8191' "$WORK/aac.txt"
check "3-byte AU packetizes (known-positive)" grep -qx 'case=small_3_bytes packets=1' "$WORK/aac.txt"
check "8191-byte AU packetizes to exactly one packet" grep -qx 'case=max_8191_bytes packets=1' "$WORK/aac.txt"
check "8191-byte AU round-trips through AacDepacketizer" grep -q 'case=max_8191_roundtrip.*aus_out=1 au_out=8191' "$WORK/aac.txt"
check "9000-byte AU produces ZERO packets (dropped)" grep -qx 'case=oversized_9000_bytes packets=0 dropped=1' "$WORK/aac.txt"
check "13-bit AU-size cannot represent 9000 (decodes 808)" grep -q 'case=au_size_9000_representable=0 .*decoded_size=808' "$WORK/aac.txt"
check "legal 8000-byte AU fragments across MTU" grep -q 'case=fragment_8000_rfc packets=[2-9][0-9]*' "$WORK/aac.txt"
check "fork AacDepacketizer does NOT reassemble RFC 3640 fragments" grep -q 'case=fragment_8000_fork_depack .*reassembled=0' "$WORK/aac.txt"
check "fragmented 9000-byte AU is misparsed (size wraps)" grep -q 'case=fragment_9000_fork_depack .*misparse=1' "$WORK/aac.txt"

# ── 3. Start the prototype origin ───────────────────────────────────────────
echo "=== origin ==="
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
while [ "$RTSP_PORT" = "$RTMP_PORT" ]; do RTSP_PORT=$(pick_port); done
"$BIN/arcly-prototype" \
    --rtmp-bind "127.0.0.1:$RTMP_PORT" --rtsp-bind "127.0.0.1:$RTSP_PORT" \
    --hls-dir "$WORK/hls" >"$WORK/proto.log" 2>&1 &
PROTO_PID=$!
if wait_port 127.0.0.1 "$RTMP_PORT" 10 && wait_port 127.0.0.1 "$RTSP_PORT" 10; then
    pass "origin listening (rtmp=$RTMP_PORT rtsp=$RTSP_PORT)"
else
    fail "origin did not start"
    echo "GATE=FAIL (origin did not start)"
    exit 1
fi

publish_rtmp() { # seconds key logfile
    ffmpeg -hide_banner -loglevel warning -re \
        -f lavfi -i "testsrc2=size=320x180:rate=15" \
        -f lavfi -i "sine=frequency=440:sample_rate=48000" \
        -t "$1" \
        -c:v libx264 -preset ultrafast -tune zerolatency -g 15 -keyint_min 15 -sc_threshold 0 \
        -pix_fmt yuv420p -c:a aac -b:a 96k -ar 48000 -ac 2 \
        -f flv "rtmp://127.0.0.1:$RTMP_PORT/live/$2" >"$3" 2>&1
}

# ── 4. Limit 1 control: RTMP H.264+AAC reaches HLS with audio ───────────────
echo "=== L1 control: RTMP audio==="
publish_rtmp 6 cam1 "$WORK/pub-cam1.log" &
PUB_PID=$!
wait "$PUB_PID"; RTMP_RC=$?; PUB_PID=
check "RTMP publisher exits 0 (rc=$RTMP_RC)" test "$RTMP_RC" -eq 0
wait_for 'ENDLIST' "$WORK/hls/live/cam1/index.m3u8" 15 "cam1 ENDLIST"
CAM1_SEG=$(ls "$WORK/hls/live/cam1"/seg*.ts 2>/dev/null | head -1)
if [ -n "$CAM1_SEG" ]; then
    note "cam1 codecs: $(list_codecs "$CAM1_SEG")"
    check "control: RTMP HLS has H.264" has_codec "$CAM1_SEG" h264
    check "control: RTMP HLS has AAC (the probe can see audio)" has_codec "$CAM1_SEG" aac
else
    fail "control: no RTMP HLS segment produced"
fi

# ── 5. Limit 1: raw RTSP publisher sends audio on channel 2 ─────────────────
echo "=== L1: RTSP ingest audio ==="
ffmpeg -hide_banner -loglevel error \
    -f lavfi -i testsrc2=size=320x180:rate=15 -t 8 \
    -c:v libx264 -preset ultrafast -tune zerolatency -g 15 -pix_fmt yuv420p \
    -f h264 "$WORK/video.h264" -y
"$BIN/rtsp_pub" --url "rtsp://127.0.0.1:$RTSP_PORT/live/cam2" \
    --video "$WORK/video.h264" --fps 15 --seconds 8 >"$WORK/pub-cam2.log" 2>&1
CAM2_RC=$?
check "raw RTSP publisher exits 0 (rc=$CAM2_RC)" test "$CAM2_RC" -eq 0
check "ANNOUNCE accepted" grep -qx 'ANNOUNCE=200' "$WORK/pub-cam2.log"
check "video SETUP accepted" grep -qx 'SETUP_VIDEO=200' "$WORK/pub-cam2.log"
check "audio SETUP refused with 404" grep -qx 'SETUP_AUDIO=404' "$WORK/pub-cam2.log"
check "RECORD accepted (publisher is never told audio was dropped)" grep -qx 'RECORD=200' "$WORK/pub-cam2.log"
check "publisher sent audio RTP on channel 2" grep -qE '^AUDIO_PACKETS=[1-9][0-9]*$' "$WORK/pub-cam2.log"
wait_for 'ENDLIST' "$WORK/hls/live/cam2/index.m3u8" 15 "cam2 ENDLIST"
CAM2_SEG=$(ls "$WORK/hls/live/cam2"/seg*.ts 2>/dev/null | head -1)
if [ -n "$CAM2_SEG" ]; then
    note "cam2 codecs: $(list_codecs "$CAM2_SEG")"
    check "RTSP HLS has H.264" has_codec "$CAM2_SEG" h264
    if has_codec "$CAM2_SEG" aac; then
        fail "RTSP HLS must NOT contain AAC (audio was silently dropped)"
    else
        pass "RTSP HLS contains no AAC (audio silently dropped)"
    fi
else
    fail "no RTSP HLS segment produced"
fi
check "origin log says RECORD/TCP ingest started with codec H264 only" \
    log_has "$WORK/proto.log" 'rtsp ingest (RECORD/TCP) started.*codec=H264'

# ── 6. Limit 1: ffmpeg AAC publisher aborts at audio SETUP 404 ──────────────
echo "=== L1: ffmpeg RTSP H.264+AAC ==="
timeout 20 ffmpeg -hide_banner -loglevel info -re \
    -f lavfi -i "testsrc2=size=320x180:rate=15" \
    -f lavfi -i "sine=frequency=440:sample_rate=48000" \
    -t 3 -c:v libx264 -preset ultrafast -tune zerolatency -g 15 -pix_fmt yuv420p \
    -c:a aac -b:a 96k -ar 48000 -ac 2 \
    -f rtsp -rtsp_transport tcp "rtsp://127.0.0.1:$RTSP_PORT/live/ffaac" \
    >"$WORK/pub-ffaac.log" 2>&1
FFAAC_RC=$?
note "ffmpeg rc=$FFAAC_RC"
check "ffmpeg AAC RTSP publisher fails (rc != 0)" test "$FFAAC_RC" -ne 0
check "ffmpeg was rejected at SETUP with 404" grep -q 'SETUP failed: 404' "$WORK/pub-ffaac.log"
if [ -e "$WORK/hls/live/ffaac/index.m3u8" ]; then
    fail "ffmpeg AAC stream must not reach HLS"
else
    pass "ffmpeg AAC stream never reached RECORD/HLS"
fi
grep -E 'SETUP failed|Could not write header|Server returned' "$WORK/pub-ffaac.log" | sed 's/^/    ffmpeg: /' | head -5

# ── 7. Limit 3: HLS sequence resets on reconnect ───────────────────────────
echo "=== L3: HLS sequence across reconnect ==="
publish_rtmp 24 seqcam "$WORK/pub-seq1.log" &
PUB_PID=$!
wait "$PUB_PID"; SEQ1_RC=$?; PUB_PID=
check "first seqcam publisher exits 0 (rc=$SEQ1_RC)" test "$SEQ1_RC" -eq 0
wait_for 'ENDLIST' "$WORK/hls/live/seqcam/index.m3u8" 20 "seqcam run1 ENDLIST"
SEQ_DIR="$WORK/hls/live/seqcam"
BEFORE_MAX=$(playlist_max_seg "$SEQ_DIR/index.m3u8")
BEFORE_SEQ=$(media_seq "$SEQ_DIR/index.m3u8")
BEFORE_SEG0=$(stat -c '%i %Y' "$SEQ_DIR/seg0.ts" 2>/dev/null)
note "run1: playlist_max_seg=$BEFORE_MAX media_sequence=$BEFORE_SEQ seg0=[$BEFORE_SEG0]"
check "first run produced more than one HLS window (max_seg>=5)" test "${BEFORE_MAX:-0}" -ge 5
check "first run media sequence advanced past 0" test "${BEFORE_SEQ:-0}" -gt 0
check "first run left seg${BEFORE_MAX}.ts on disk" test -f "$SEQ_DIR/seg$BEFORE_MAX.ts"

publish_rtmp 6 seqcam "$WORK/pub-seq2.log" &
PUB_PID=$!
wait "$PUB_PID"; SEQ2_RC=$?; PUB_PID=
check "second seqcam publisher exits 0 (rc=$SEQ2_RC)" test "$SEQ2_RC" -eq 0
wait_for 'ENDLIST' "$SEQ_DIR/index.m3u8" 15 "seqcam run2 ENDLIST"
AFTER_MAX=$(playlist_max_seg "$SEQ_DIR/index.m3u8")
AFTER_SEQ=$(media_seq "$SEQ_DIR/index.m3u8")
AFTER_SEG0=$(stat -c '%i %Y' "$SEQ_DIR/seg0.ts" 2>/dev/null)
note "run2: playlist_max_seg=$AFTER_MAX media_sequence=$AFTER_SEQ seg0=[$AFTER_SEG0] disk_max_seg=$(dir_max_seg "$SEQ_DIR")"
check "second run media sequence is 0 (restarted)" test "${AFTER_SEQ:-x}" = "0"
check "second run media sequence went BACKWARDS vs run1" test "${AFTER_SEQ:-999}" -lt "${BEFORE_SEQ:-0}"
check "second run did not reach run1's last segment" test "${AFTER_MAX:-0}" -lt "${BEFORE_MAX:-0}"
if [ "$BEFORE_SEG0" = "$AFTER_SEG0" ]; then
    fail "seg0.ts was not overwritten (inode+mtime unchanged: [$AFTER_SEG0])"
else
    pass "seg0.ts was overwritten by the restarted numbering"
fi
check "run1's highest seg${BEFORE_MAX}.ts is now stale/orphaned" test -f "$SEQ_DIR/seg$BEFORE_MAX.ts"

# ── 8. Source pinpoints (current vendored fork) ─────────────────────────────
echo "=== source pinpoints ==="
check "egress.rs: ANNOUNCE caches video-only SDP config" \
    grep -qF 'announce_config = sdp.video_config_annexb();' "$SRC/protocol/rtsp/egress.rs"
check "egress.rs: RECORD takes only video_udp (audio_udp never taken)" \
    grep -qF 'match video_udp.take()' "$SRC/protocol/rtsp/egress.rs"
check "egress.rs: RECORD path never takes audio_udp" \
    bash -c "! grep -qF 'audio_udp.take()' '$SRC/protocol/rtsp/egress.rs'"
check "egress.rs: drain_record ignores every non-zero interleaved channel" \
    grep -qF 'if frame.channel != 0 {' "$SRC/protocol/rtsp/egress.rs"
check "egress.rs: publisher audio SETUP requires a pre-existing advertised AAC track" \
    grep -qF '.and_then(|h| aac_track(&h))' "$SRC/protocol/rtsp/egress.rs"
check "rtp.rs: hard 8191-byte AUC cap" \
    grep -qF 'pub const MAX_AAC_AU_SIZE: usize = 8191;' "$SRC/protocol/rtp.rs"
check "rtp.rs: oversized AU returns without emitting an error or packet" \
    grep -qF 'if au.len() > MAX_AAC_AU_SIZE {' "$SRC/protocol/rtp.rs"
check "packager/mod.rs: segment counter is post-incremented" \
    grep -qF 'self.engine.seq += 1;' "$SRC/packager/mod.rs"
check "packager/engine.rs: SegmentEngine starts at seq 0" \
    grep -qF 'seq: 0,' "$SRC/packager/engine.rs"
check "packager/playlist.rs: HlsPlaylist starts at media_sequence 0" \
    grep -qF 'media_sequence: 0,' "$SRC/packager/playlist.rs"
check "crates/media/src/lib.rs: one HlsSegmenter::new per live stream (no seq argument)" \
    grep -qF 'HlsSegmenter::new(' "$CRATES/media/src/lib.rs"

# ── 9. Shut the origin down cleanly ─────────────────────────────────────────
echo "=== shutdown ==="
kill -TERM "$PROTO_PID" 2>/dev/null
wait "$PROTO_PID"; PROTO_RC=$?; PROTO_PID=
check "origin exits 0 on SIGTERM (rc=$PROTO_RC)" test "$PROTO_RC" -eq 0

echo
if [ "$FAILS" -eq 0 ]; then
    echo "GATE=PASS checks=$checks"
    exit 0
else
    echo "GATE=FAIL checks=$checks failures=$FAILS"
    exit 1
fi
