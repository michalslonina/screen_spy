#!/usr/bin/env bash
# WHEP live-playback assumptions gate (screen-spy task #22).
#
# Flow: build -> analyzer self-check -> arcly RTMP ingest + WHEP signaling ->
# ffmpeg H.264 publish -> known-negative HTTP controls -> real str0m WHEP
# viewer over UDP -> teardown -> orphan verification.
#
# Every check is printed as `check <name> PASS|FAIL <exact numbers>`, the run
# ends with `PROTOTYPE: PASS|FAIL`, and the exit status mirrors it. Full output
# is appended to ~/.cache/larg-logs/$(date +%F).log.
set -u

HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)

LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
# Keep stdout for the caller and the complete transcript in the daily log.
exec > >(tee -a "$LOG") 2>&1

MNICE="$HOME/.local/bin/mnice"
BIN="$HERE/target/release/whep-live"
AGENT="cam"
TAG="whep-gate-$$"
SECRET="gate-secret-$$-${RANDOM}${RANDOM}"
DURATION=5
TMP=$(mktemp -d "${TMPDIR:-/tmp}/whep-gate.XXXXXX")

FAIL=0
SERVER_PID=""
FF_PID=""
VIEW_RC=0
# NOTE: `date +%s%3N` prints seconds + full nanoseconds on this box (the width
# is ignored), so deltas are nanoseconds. Normalise explicitly here.
START_NS=$(date +%s%N)

printf '\n===== whep-live gate run=%s at %s =====\n' "$$" "$(date -Is)"

check() {
    local name=$1 status=$2
    shift 2
    printf 'check %s %s %s\n' "$name" "$status" "$*"
    [ "$status" = PASS ] || FAIL=1
}

cleanup() {
    local pids=()
    if [ -n "$FF_PID" ]; then
        pids+=("$FF_PID")
        kill "$FF_PID" 2>/dev/null || true
    fi
    if [ -n "$SERVER_PID" ]; then
        pids+=("$SERVER_PID")
        kill "$SERVER_PID" 2>/dev/null || true
    fi
    [ ${#pids[@]} -eq 0 ] && return 0

    local i p st any
    for i in 1 2 3 4 5 6 7 8 9 10; do
        any=0
        for p in "${pids[@]}"; do
            if kill -0 "$p" 2>/dev/null; then
                st=$(awk '{print $3}' "/proc/$p/stat" 2>/dev/null || echo X)
                [ "$st" = Z ] || any=1
            fi
        done
        [ "$any" -eq 0 ] && break
        sleep 0.2
    done
    for p in "${pids[@]}"; do
        kill -9 "$p" 2>/dev/null || true
    done
    for p in "${pids[@]}"; do
        wait "$p" 2>/dev/null || true
    done
    FF_PID=""
    SERVER_PID=""
    return 0
}

finish() {
    trap - EXIT
    cleanup
    sleep 0.2

    local leftovers
    leftovers=$(
        pgrep -af "whep-gate-$$" 2>/dev/null || true
        pgrep -af "gate-secret-$$-" 2>/dev/null || true
    )
    if [ -n "$leftovers" ]; then
        check orphan-cleanup FAIL "leftover processes: $(printf '%s' "$leftovers" | tr '\n' ';')"
    else
        check orphan-cleanup PASS "no ffmpeg/server processes with run tag $$ remain"
    fi

    local end_ns
    end_ns=$(date +%s%N)
    printf 'GATE_WALL_MS %s\n' "$(((end_ns - START_NS) / 1000000))"
    if [ "$FAIL" -eq 0 ]; then
        printf 'PROTOTYPE: PASS\n'
        exit 0
    fi
    printf 'PROTOTYPE: FAIL\n'
    exit 1
}
trap cleanup EXIT

# ---------------------------------------------------------------- build -----
printf '\n-- build (mnice) --\n'
if ! ( cd "$HERE" && "$MNICE" cargo build --release ); then
    check build FAIL "cargo build --release exited nonzero"
    finish
fi
[ -x "$BIN" ] || { check build FAIL "missing binary $BIN"; finish; }
check build PASS "target/release/whep-live built"

# ------------------------------------------------- analyzer self-check ------
# Known-positive control for the frame counter: a synthetic H.264 access-unit
# sequence must yield exactly 3 frames / 5 packets / NAL {1,5,7,8}, and the
# known-negatives (wrong PT ignored, backward sequence flagged, 2^16 wrap OK)
# must hold, or the measurement code is not trustworthy.
printf '\n-- analyzer self-check --\n'
SELF=$("$BIN" selfcheck 2>/dev/null || true)
printf '%s\n' "$SELF"
case "$SELF" in
    "SELFCHECK PASS positive_frames=3 positive_packets=5 positive_nal=1,5,7,8 "*)
        check analyzer-selfcheck PASS "$SELF"
        ;;
    *)
        check analyzer-selfcheck FAIL "$SELF"
        finish
        ;;
esac

# ---------------------------------------------------------------- server ----
printf '\n-- server (arcly Engine + RTMP + WHEP) --\n'
"$BIN" serve --secret "$SECRET" --agent "$AGENT" >"$TMP/server.out" 2>&1 &
SERVER_PID=$!

READY=""
for _ in $(seq 1 100); do
    if grep -q '^READY ' "$TMP/server.out" 2>/dev/null &&
        grep -q '^TOKEN ' "$TMP/server.out" 2>/dev/null; then
        break
    fi
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
done

READY_LINE=$(grep -m1 '^READY ' "$TMP/server.out" 2>/dev/null || true)
RTMP_BIND=$(printf '%s' "$READY_LINE" | sed -E 's/.*rtmp=([^ ]+).*/\1/')
WHEP_BASE=$(printf '%s' "$READY_LINE" | sed -E 's/.*whep=([^ ]+).*/\1/')
TOKEN=$(awk '/^TOKEN /{print $2; exit}' "$TMP/server.out" 2>/dev/null)
if [ -z "$READY_LINE" ] || [ -z "$TOKEN" ] || [ "${WHEP_BASE#http://}" = "$WHEP_BASE" ]; then
    printf 'server log:\n'
    tail -n 40 "$TMP/server.out"
    check server-ready FAIL "no READY/TOKEN lines (rtmp='$RTMP_BIND' whep='$WHEP_BASE')"
    finish
fi
RTMP_HOST=${RTMP_BIND%:*}
RTMP_PORT=${RTMP_BIND##*:}
check server-ready PASS "rtmp=$RTMP_BIND whep=$WHEP_BASE token_len=${#TOKEN}"

# RTMP listener reachable over TCP.
rtmp_up=0
for _ in $(seq 1 100); do
    if (exec 3<>"/dev/tcp/$RTMP_HOST/$RTMP_PORT") 2>/dev/null; then
        exec 3>&- 2>/dev/null || true
        rtmp_up=1
        break
    fi
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
done
[ "$rtmp_up" -eq 1 ] &&
    check rtmp-listening PASS "tcp $RTMP_BIND accepts connections" ||
    check rtmp-listening FAIL "could not connect to $RTMP_BIND"

# WHEP HTTP health endpoint.
http_up=0
for _ in $(seq 1 50); do
    if curl -fsS --max-time 2 "$WHEP_BASE/health" >"$TMP/health.json" 2>/dev/null; then
        http_up=1
        break
    fi
    kill -0 "$SERVER_PID" 2>/dev/null || break
    sleep 0.1
done
if [ "$http_up" -eq 1 ]; then
    check http-health PASS "GET /health -> $(tr -d '\n' <"$TMP/health.json")"
else
    check http-health FAIL "GET $WHEP_BASE/health did not answer"
fi

# ---------------------------------------------------------------- publish ---
printf '\n-- ffmpeg RTMP publish (H.264, testsrc2 640x360@30) --\n'
"$MNICE" ffmpeg -nostdin -hide_banner -loglevel warning -re \
    -f lavfi -i "testsrc2=size=640x360:rate=30" \
    -c:v libx264 -preset ultrafast -tune zerolatency -profile:v baseline \
    -pix_fmt yuv420p -g 60 -b:v 1200k -maxrate 1200k -bufsize 2400k \
    -t 40 -metadata title="$TAG" -f flv \
    "rtmp://$RTMP_BIND/live/$AGENT" >"$TMP/ffmpeg.out" 2>&1 &
FF_PID=$!

live=0
for _ in $(seq 1 100); do
    HEALTH=$(curl -fsS --max-time 2 "$WHEP_BASE/health" 2>/dev/null || true)
    if printf '%s' "$HEALTH" | grep -q "\"$AGENT\""; then
        live=1
        break
    fi
    kill -0 "$FF_PID" 2>/dev/null || break
    sleep 0.1
done
if [ "$live" -eq 1 ]; then
    check ffmpeg-publish PASS "agent=$AGENT live per /health ($(printf '%s' "$HEALTH" | tr -d '\n'))"
else
    printf 'ffmpeg log:\n'
    tail -n 30 "$TMP/ffmpeg.out"
    check ffmpeg-publish FAIL "agent=$AGENT never appeared in /health"
fi

# ------------------------------------------------- negative controls --------
printf '\n-- negative control: wrong playback token --\n'
WRONG_OUT=$("$BIN" probe \
    --url "$WHEP_BASE/media/whep/$AGENT/wrong-token" \
    --offer real --expect 401 2>/dev/null || true)
printf '%s\n' "$WRONG_OUT"
WRONG_STATUS=$(printf '%s\n' "$WRONG_OUT" | sed -n 's/^PROBE status=\([0-9][0-9]*\) .*/\1/p' | head -1)
WRONG_ANSWER=$(printf '%s\n' "$WRONG_OUT" | sed -n 's/.*answer_present=\([a-z]*\).*/\1/p' | head -1)
if { [ "$WRONG_STATUS" = 401 ] || [ "$WRONG_STATUS" = 403 ]; } &&
    [ "$WRONG_ANSWER" = false ]; then
    check wrong-token-denied PASS "status=$WRONG_STATUS answer_present=false (401/403 accepted)"
else
    check wrong-token-denied FAIL "status='${WRONG_STATUS:-none}' answer_present='${WRONG_ANSWER:-none}'"
fi

printf '\n-- negative control: garbage SDP offer --\n'
GARBAGE_OUT=$("$BIN" probe \
    --url "$WHEP_BASE/media/whep/$AGENT/$TOKEN" \
    --offer garbage --expect 400 2>/dev/null || true)
printf '%s\n' "$GARBAGE_OUT"
GARBAGE_STATUS=$(printf '%s\n' "$GARBAGE_OUT" | sed -n 's/^PROBE status=\([0-9][0-9]*\) .*/\1/p' | head -1)
GARBAGE_ANSWER=$(printf '%s\n' "$GARBAGE_OUT" | sed -n 's/.*answer_present=\([a-z]*\).*/\1/p' | head -1)
if [ "$GARBAGE_STATUS" = 400 ] && [ "$GARBAGE_ANSWER" = false ]; then
    check garbage-offer-rejected PASS "status=400 answer_present=false"
else
    check garbage-offer-rejected FAIL "status='${GARBAGE_STATUS:-none}' answer_present='${GARBAGE_ANSWER:-none}'"
fi

# ---------------------------------------------------------------- viewer ----
printf '\n-- positive control: str0m WHEP viewer over UDP --\n'
HZ=$(getconf CLK_TCK 2>/dev/null || echo 100)
CPU0=$(awk '{print $14+$15}' "/proc/$SERVER_PID/stat" 2>/dev/null || true)
VIEW_T0=$(date +%s%N)
VIEW_OUT=$("$BIN" view \
    --url "$WHEP_BASE/media/whep/$AGENT/$TOKEN" \
    --duration "$DURATION" 2>"$TMP/view.err") || VIEW_RC=$?
VIEW_T1=$(date +%s%N)
CPU1=$(awk '{print $14+$15}' "/proc/$SERVER_PID/stat" 2>/dev/null || true)
VIEW_WALL_MS=$(((VIEW_T1 - VIEW_T0) / 1000000))

printf '%s\n' "$VIEW_OUT"
if [ "$VIEW_RC" -ne 0 ]; then
    printf 'viewer stderr:\n'
    tail -n 30 "$TMP/view.err"
fi

# Surface and aggregate the viewer's own check lines.
CLIENT_FAIL=0
while IFS= read -r line; do
    case "$line" in
        "check "*)
            rest=${line#check }
            status=${rest#* }
            status=${status%% *}
            [ "$status" = PASS ] || CLIENT_FAIL=1
            ;;
    esac
done <<<"$VIEW_OUT"

RESULT_OK=0
case "$VIEW_OUT" in
    *"RESULT PASS"*) RESULT_OK=1 ;;
esac
if [ "$VIEW_RC" -eq 0 ] && [ "$CLIENT_FAIL" -eq 0 ] && [ "$RESULT_OK" -eq 1 ]; then
    check client-result PASS "rc=0 all viewer check lines PASS RESULT=PASS"
else
    check client-result FAIL "rc=$VIEW_RC client_fail=$CLIENT_FAIL result_pass=$RESULT_OK"
fi

FRAMES=$(printf '%s\n' "$VIEW_OUT" | sed -n 's/^FRAMES //p' | tail -1)
FPS=$(printf '%s\n' "$VIEW_OUT" | sed -n 's/^FPS //p' | tail -1)
FIRST_RTP_MS=$(printf '%s\n' "$VIEW_OUT" | sed -n 's/^FIRST_RTP_MS //p' | tail -1)
PACKETS=$(printf '%s\n' "$VIEW_OUT" | sed -n 's/^PACKETS //p' | tail -1)
NAL_TYPES=$(printf '%s\n' "$VIEW_OUT" | sed -n 's/^NAL_TYPES //p' | tail -1)
SEQ_VIOLATIONS=$(printf '%s\n' "$VIEW_OUT" | sed -n 's/^SEQ_VIOLATIONS //p' | tail -1)

if [ -n "${FRAMES:-}" ] && [ "$FRAMES" -ge 30 ] 2>/dev/null &&
    [ -n "${FIRST_RTP_MS:-}" ] && [ "$FIRST_RTP_MS" != none ]; then
    check frames-positive PASS "frames=$FRAMES packets=$PACKETS fps=$FPS first_rtp_ms=$FIRST_RTP_MS nal=$NAL_TYPES seq_violations=$SEQ_VIOLATIONS"
else
    check frames-positive FAIL "frames='${FRAMES:-none}' first_rtp_ms='${FIRST_RTP_MS:-none}'"
fi

# Server CPU over the viewer window (informational, never a gate failure).
if [ -n "${CPU0:-}" ] && [ -n "${CPU1:-}" ]; then
    CPU_TICKS=$((CPU1 - CPU0))
    CPU_PCT=$(awk -v d="$CPU_TICKS" -v hz="$HZ" -v w="$VIEW_WALL_MS" \
        'BEGIN { if (w > 0) printf "%.2f", d * 100000 / (hz * w); else print "0.00" }')
else
    CPU_TICKS="n/a"
    CPU_PCT="n/a"
fi
printf 'SERVER_CPU_TICKS %s (HZ=%s)\n' "$CPU_TICKS" "$HZ"
printf 'SERVER_CPU_PCT %s\n' "$CPU_PCT"
printf 'VIEW_WALL_MS %s\n' "$VIEW_WALL_MS"

finish
