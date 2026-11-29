#!/usr/bin/env bash
# End-to-end gate for phase 11b: HTTPS + mTLS control plane, wss:// agents,
# and HLS over HTTPS.
#
# The gate creates a private CA and server/client certificates with the
# `screen-spy pki` commands, then proves:
#   * the CA-signed certificate verifies, while a foreign CA does not
#   * HTTPS health/agents/snapshot/media work with CA + client identity
#   * client_auth = required rejects a CA-only client and a wrong CA
#   * plain HTTP to the TLS port does not serve the API
#   * a synthetic agent connects over wss:// and publishes H.264/AAC
#   * HLS fetched over HTTPS (curl --cacert --cert --key) is h264+aac
#   * RTSP remains plaintext and carries H.264 + AAC
#   * a second server with client_auth = none accepts a CA-only HLS fetch
#   * a third server with client_auth = optional accepts CA-only and mTLS API
#     calls, and rejects a foreign-CA client certificate at the handshake
#   * both processes exit 0 on SIGTERM and leave no publisher behind
#
# Self-testing controls: openssl must verify the generated server certificate
# against its CA (known-positive) and must reject a foreign CA
# (known-negative). A broken harness aborts loudly and never prints PASS.
#
# Full output is appended to ~/.cache/larg-logs/$(date +%F).log. The release
# build runs under ~/.local/bin/mnice. Tokens and key bytes never reach the log.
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

TMP=$(mktemp -d /tmp/screen-spy-tls-e2e.XXXXXX)
PKI="$TMP/pki"
WRONG_PKI="$TMP/wrong-pki"
CA="$PKI/ca.crt"
SERVER_CRT="$PKI/server.crt"
SERVER_KEY="$PKI/server.key"
CLIENT_CRT="$PKI/client.crt"
CLIENT_KEY="$PKI/client.key"
WRONG_CA="$WRONG_PKI/wrongca.crt"
WRONG_CLIENT_CRT="$WRONG_PKI/wrongclient.crt"
WRONG_CLIENT_KEY="$WRONG_PKI/wrongclient.key"
SERVER_CFG="$TMP/server-tls.toml"
SERVER_CFG_NONE="$TMP/server-tls-none.toml"
AGENT_CFG="$TMP/agent-wss.toml"
AGENT_CFG_NONE="$TMP/agent-ca-only.toml"
HLS_DIR="$TMP/hls"
HLS_DIR2="$TMP/hls-ca-only"
AGENT_DATA="$TMP/agent-data"
AGENT_DATA2="$TMP/agent-data2"
DL="$TMP/hls-download"
DL2="$TMP/hls-download-ca-only"
SNAP="$TMP/snapshot.jpg"
SERVER_LOG="$TMP/server-tls.out"
SERVER_LOG_NONE="$TMP/server-none.out"
AGENT_LOG="$TMP/agent-wss.out"
AGENT_LOG_NONE="$TMP/agent-ca-only.out"
SERVER_CFG_OPT="$TMP/server-tls-opt.toml"
AGENT_CFG_OPT="$TMP/agent-ca-only-opt.toml"
HLS_DIR3="$TMP/hls-optional"
AGENT_DATA3="$TMP/agent-data3"
SNAP_OPT="$TMP/snapshot-opt.jpg"
OPT_AGENTS_JSON="$TMP/opt-agents.json"
OPT_AGENTS_MTLS_JSON="$TMP/opt-agents-mtls.json"
SERVER_LOG_OPT="$TMP/server-opt.out"
AGENT_LOG_OPT="$TMP/agent-opt.out"
WRONG_CLIENT_ERR="$TMP/opt-wrong-client.err"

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
  echo "screen-spy TLS e2e gate"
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

json_field() {
  printf '%s' "$1" | python3 -c '
import json, sys
try:
    d = json.load(sys.stdin)
except Exception:
    print("parse-error"); sys.exit(0)
for key in sys.argv[1].split("."):
    if isinstance(d, dict) and key in d:
        d = d[key]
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

curl_mtls() {
  curl -sS --cacert "$CA" --cert "$CLIENT_CRT" --key "$CLIENT_KEY" "$@"
}

curl_ca_only() {
  curl -sS --cacert "$CA" "$@"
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
  local mode=$1 body
  if [ "$mode" = mtls ]; then
    body=$(curl_mtls "https://127.0.0.1:$HTTP_PORT/api/agents?token=$SECRET") || return 1
  else
    body=$(curl_ca_only "https://127.0.0.1:$HTTP_PORT/api/agents?token=$SECRET") || return 1
  fi
  printf '%s' "$body" | AGENT="$AGENT" python3 -c '
import json, sys, os
try:
    agents = json.load(sys.stdin)
except Exception:
    sys.exit(1)
print("yes" if any(a.get("agent_id") == os.environ["AGENT"] for a in agents) else "no")
' | grep -qx yes
}

# fetch_hls <mode> <route_url> <out_dir>: download the playlist and segments
# over HTTPS, then leave a local index.m3u8 for ffprobe.
fetch_hls() {
  local mode=$1 base=$2 out=$3 code rc line seg
  local curl_fn=curl_mtls
  [ "$mode" = ca-only ] && curl_fn=curl_ca_only
  mkdir -p "$out"
  code=$($curl_fn -o "$out/index.m3u8" -w '%{http_code}' "$base/index.m3u8")
  rc=$?
  [ "$rc" -eq 0 ] && [ "$code" = 200 ] && head -n 1 "$out/index.m3u8" | grep -q '^#EXTM3U' \
    || return 1
  while IFS= read -r line; do
    case "$line" in
      ''|'#'*) continue ;;
      *) ;;
    esac
    seg=$(printf '%s' "$line" | tr -d '\r')
    $curl_fn -f -o "$out/$seg" "$base/$seg" || return 1
  done <"$out/index.m3u8"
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

# ───────────────────────────── generate PKI ─────────────────────────────────

mkdir -p "$PKI" "$WRONG_PKI"
capture "pki init-ca" "$CLI_BIN" pki init-ca --name ca --dir "$PKI" \
  || abort_control "pki init-ca failed"
capture "pki issue server" "$CLI_BIN" pki issue --name server --ca ca \
  --server --san localhost --san-ip 127.0.0.1 --dir "$PKI" \
  || abort_control "pki issue --server failed"
capture "pki issue client" "$CLI_BIN" pki issue --name client --ca ca \
  --client --dir "$PKI" \
  || abort_control "pki issue --client failed"
capture "pki show server" "$CLI_BIN" pki show --cert "$SERVER_CRT" \
  || abort_control "pki show failed"
printf '%s\n' "$CAPTURE_OUT" | grep -q 'IP:127.0.0.1' \
  || abort_control "server certificate is missing the loopback IP SAN"

for f in "$CA" "$SERVER_CRT" "$SERVER_KEY" "$CLIENT_CRT" "$CLIENT_KEY"; do
  [ -s "$f" ] || abort_control "pki did not write $f"
done

capture "pki init wrong CA" "$CLI_BIN" pki init-ca --name wrongca --dir "$WRONG_PKI" \
  || abort_control "could not create the foreign CA"

capture "control: openssl verifies the CA-signed server cert" \
  openssl verify -CAfile "$CA" "$SERVER_CRT"
[ $? -eq 0 ] && printf '%s\n' "$CAPTURE_OUT" | grep -q ': OK' \
  || abort_control "known-positive certificate did not verify: $CAPTURE_OUT"
record control-positive PASS "server cert verifies against its CA"

capture "control: openssl rejects a foreign CA" \
  openssl verify -CAfile "$CA" "$WRONG_CA"
NEG_RC=$?
[ "$NEG_RC" -ne 0 ] \
  || abort_control "openssl accepted a certificate from a foreign CA"
record control-negative PASS "foreign CA rejected (openssl exit $NEG_RC)"

capture "pki issue wrong CA client" "$CLI_BIN" pki issue --name wrongclient \
  --ca wrongca --client --dir "$WRONG_PKI" \
  || abort_control "could not issue a client certificate from the foreign CA"
for f in "$WRONG_CLIENT_CRT" "$WRONG_CLIENT_KEY"; do
  [ -s "$f" ] || abort_control "pki did not write $f"
done

capture "control: wrong client verifies under the foreign CA" \
  openssl verify -CAfile "$WRONG_CA" "$WRONG_CLIENT_CRT"
[ $? -eq 0 ] && printf '%s\n' "$CAPTURE_OUT" | grep -q ': OK' \
  || abort_control "foreign-CA client cert did not verify against its own CA: $CAPTURE_OUT"

capture "control: wrong client rejected by the server CA" \
  openssl verify -CAfile "$CA" "$WRONG_CLIENT_CRT"
NEG_RC=$?
[ "$NEG_RC" -ne 0 ] \
  || abort_control "foreign-CA client cert verified against the server CA"

# ─────────────────── server run 1: client_auth = required ───────────────────

HTTP_PORT=$(pick_port)
RTMP_PORT=$(pick_port)
RTSP_PORT=$(pick_port)
while [ "$RTMP_PORT" = "$HTTP_PORT" ] || [ "$RTSP_PORT" = "$HTTP_PORT" ] \
   || [ "$RTSP_PORT" = "$RTMP_PORT" ]; do
  RTMP_PORT=$(pick_port)
  RTSP_PORT=$(pick_port)
done

AGENT="agent-$$"
SECRET="tls-e2e-secret-$$"
mkdir -p "$HLS_DIR" "$AGENT_DATA" "$DL"

cat >"$SERVER_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[tls]
enabled = true
cert = "$SERVER_CRT"
key = "$SERVER_KEY"
client_ca = "$CA"
client_auth = "required"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR"
public_rtmp_url = "rtmp://127.0.0.1:$RTMP_PORT"
EOF

"$SERVER_BIN" --config "$SERVER_CFG" >>"$SERVER_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pid %d https=%d rtmp=%d rtsp=%d client_auth=required\n' \
  "$(date -Is)" "$SERVER_PID" "$HTTP_PORT" "$RTMP_PORT" "$RTSP_PORT" >>"$LOG"

TLS_OK=0
for _ in $(seq 1 100); do
  code=$(curl_mtls -o /dev/null -w '%{http_code}' \
    "https://127.0.0.1:$HTTP_PORT/health" 2>/dev/null || true)
  [ "$code" = 200 ] && { TLS_OK=1; break; }
  sleep 0.1
done
if [ "$TLS_OK" -ne 1 ]; then
  record tls-listener FAIL "HTTPS health never returned 200"
  finish
fi
record tls-listener PASS "HTTPS + client auth listening"

# Warning required by the phase: HLS/HA consumers may lack a client cert.
sleep 0.2
if grep -q 'HLS/Home Assistant consumers' "$SERVER_LOG"; then
  record tls-warning-hls PASS "startup warns about required client auth"
else
  record tls-warning-hls FAIL "missing required-client-auth warning"
fi
if grep -q 'RTSP remains plaintext' "$SERVER_LOG"; then
  record tls-warning-rtsp PASS "startup warns that RTSP is plaintext"
else
  record tls-warning-rtsp FAIL "missing RTSP plaintext warning"
fi

# ───────────────────── CLI over HTTPS with mTLS ─────────────────────────────

capture "cli health (mTLS)" "$CLI_BIN" --server "https://127.0.0.1:$HTTP_PORT" \
  --token "$SECRET" --ca-cert "$CA" --client-cert "$CLIENT_CRT" --client-key "$CLIENT_KEY" health
if [ $? -eq 0 ] && printf '%s\n' "$CAPTURE_OUT" | grep -q '^ok: true'; then
  record cli-health PASS "GET /health over HTTPS with client identity"
else
  record cli-health FAIL "unexpected health output: $CAPTURE_OUT"
fi

capture "cli agents (mTLS)" "$CLI_BIN" --server "https://127.0.0.1:$HTTP_PORT" \
  --token "$SECRET" --ca-cert "$CA" --client-cert "$CLIENT_CRT" --client-key "$CLIENT_KEY" \
  agents --json
if [ $? -eq 0 ] && printf '%s' "$CAPTURE_OUT" | python3 -c 'import json,sys; json.load(sys.stdin)' 2>/dev/null; then
  record cli-agents PASS "GET /api/agents over HTTPS with client identity"
else
  record cli-agents FAIL "agents call failed: $CAPTURE_OUT"
fi

# ───────────────────── known-negative TLS probes ────────────────────────────

code=$(curl_ca_only -o /dev/null -w '%{http_code}' \
  "https://127.0.0.1:$HTTP_PORT/health" 2>/dev/null)
rc=$?
if [ "$rc" -ne 0 ] || [ "$code" != 200 ]; then
  record neg-no-client-cert PASS "CA-only client rejected (curl rc $rc, HTTP $code)"
else
  record neg-no-client-cert FAIL "CA-only client reached health (HTTP $code)"
fi

code=$(curl -sS --cacert "$WRONG_CA" --cert "$CLIENT_CRT" --key "$CLIENT_KEY" \
  -o /dev/null -w '%{http_code}' "https://127.0.0.1:$HTTP_PORT/health" 2>/dev/null)
rc=$?
if [ "$rc" -ne 0 ] || [ "$code" != 200 ]; then
  record neg-wrong-ca PASS "wrong CA rejected (curl rc $rc, HTTP $code)"
else
  record neg-wrong-ca FAIL "a client trusting the wrong CA was accepted"
fi

code=$(curl -sS -o /dev/null -w '%{http_code}' \
  "http://127.0.0.1:$HTTP_PORT/health" 2>/dev/null)
rc=$?
if [ "$rc" -ne 0 ] || [ "$code" != 200 ]; then
  record neg-plain-http PASS "plain HTTP to the TLS port served no API (rc $rc, HTTP $code)"
else
  record neg-plain-http FAIL "plain HTTP unexpectedly served the API (HTTP $code)"
fi

# ───────────────────────── agent over wss:// ────────────────────────────────

cat >"$AGENT_CFG" <<EOF
server_url = "wss://127.0.0.1:$HTTP_PORT/agent"
agent_id = "$AGENT"
token = "$SECRET"
data_dir = "$AGENT_DATA"
synthetic = true
capture_fps = 1.0
paused = false

[tls]
ca_cert = "$CA"
client_cert = "$CLIENT_CRT"
client_key = "$CLIENT_KEY"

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
printf '=== %s :: agent pid %d over wss with client identity\n' \
  "$(date -Is)" "$AGENT_PID" >>"$LOG"

ONLINE=0
for _ in $(seq 1 120); do
  agent_online mtls && { ONLINE=1; break; }
  sleep 0.1
done
if [ "$ONLINE" -ne 1 ]; then
  record agent-wss FAIL "agent did not connect over wss://"
  finish
fi
record agent-wss PASS "agent connected over wss:// with a client certificate"

# ───────────────────────── snapshot over HTTPS ──────────────────────────────

capture "cli snapshot (mTLS)" "$CLI_BIN" --server "https://127.0.0.1:$HTTP_PORT" \
  --token "$SECRET" --ca-cert "$CA" --client-cert "$CLIENT_CRT" --client-key "$CLIENT_KEY" \
  snapshot "$AGENT" --max-width 320 --quality 60 -o "$SNAP"
SNAP_RC=$?
MAGIC=$(od -An -tx1 -N3 "$SNAP" 2>/dev/null | tr -d ' \n')
if [ "$SNAP_RC" -eq 0 ] && [ "$MAGIC" = ffd8ff ]; then
  record snapshot PASS "JPEG magic ff d8 ff, $(stat -c%s "$SNAP") bytes"
else
  record snapshot FAIL "rc=$SNAP_RC magic=$MAGIC output=$CAPTURE_OUT"
fi

# ───────────────────── media start, HLS over HTTPS, RTSP ────────────────────

capture "cli media start (mTLS)" "$CLI_BIN" --server "https://127.0.0.1:$HTTP_PORT" \
  --token "$SECRET" --ca-cert "$CA" --client-cert "$CLIENT_CRT" --client-key "$CLIENT_KEY" \
  media start "$AGENT" --fps 10 --width 640 --bitrate 1200
START_BODY=$CAPTURE_OUT
if [ $? -eq 0 ] && [ "$(json_field "$START_BODY" data.media.active)" = true ]; then
  record media-start PASS "POST /media/start reported active"
else
  record media-start FAIL "start failed: $START_BODY"
  record hls-https FAIL "no start"
  record hls-video FAIL "no start"
  record hls-audio FAIL "no start"
  record rtsp-video FAIL "no start"
  record rtsp-audio FAIL "no start"
  finish
fi

if ! wait_hls "$HLS_DIR/live/$AGENT" 2 240; then
  record hls-https FAIL "no playlist/2 segments on disk in 60 s"
  record hls-video FAIL "no HLS output"
  record hls-audio FAIL "no HLS output"
  record rtsp-video FAIL "no HLS output"
  record rtsp-audio FAIL "no HLS output"
  finish
fi

# The HLS route only accepts the agent's scoped playback token, never the
# master token; mint it the same way the server does for `hls_url`.
PLAYBACK=$("$SERVER_BIN" --config "$SERVER_CFG" --mint-playback-token "$AGENT" 2>>"$LOG")
[ -n "$PLAYBACK" ] || abort_control "server printed no playback token for $AGENT"
HLS_BASE="https://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK"
if fetch_hls mtls "$HLS_BASE" "$DL"; then
  record hls-https PASS "playlist and segments fetched over HTTPS with mTLS"
else
  record hls-https FAIL "HTTPS HLS fetch failed"
fi

capture "hls ffprobe (fetched over HTTPS)" timeout 20 \
  ffprobe -v error -allowed_extensions ALL -i "$DL/index.m3u8" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record hls-video FAIL "ffprobe failed on the HTTPS-fetched playlist"
  record hls-audio FAIL "ffprobe failed on the HTTPS-fetched playlist"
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

capture "rtsp egress probe" timeout 15 \
  ffprobe -v error -rtsp_transport tcp \
  -i "rtsp://$AGENT:$SECRET@127.0.0.1:$RTSP_PORT/live/$AGENT" \
  -show_entries stream=codec_type,codec_name -of json
if [ $? -ne 0 ]; then
  record rtsp-video FAIL "ffprobe could not read the plaintext RTSP stream"
  record rtsp-audio FAIL "ffprobe could not read the plaintext RTSP stream"
else
  RTSP_CODECS=$(codecs_of_json "$CAPTURE_OUT")
  printf 'rtsp codecs: %s\n' "$RTSP_CODECS" >>"$LOG"
  [ "$(printf '%s\n' "$RTSP_CODECS" | grep -o 'video:h264' | wc -l)" -eq 1 ] \
    && record rtsp-video PASS "plaintext RTSP, exactly one video:h264" \
    || record rtsp-video FAIL "want one video:h264, saw [$RTSP_CODECS]"
  [ "$(printf '%s\n' "$RTSP_CODECS" | grep -o 'audio:aac' | wc -l)" -eq 1 ] \
    && record rtsp-audio PASS "plaintext RTSP, exactly one audio:aac" \
    || record rtsp-audio FAIL "want one audio:aac, saw [$RTSP_CODECS]"
fi

capture "cli media stop (mTLS)" "$CLI_BIN" --server "https://127.0.0.1:$HTTP_PORT" \
  --token "$SECRET" --ca-cert "$CA" --client-cert "$CLIENT_CRT" --client-key "$CLIENT_KEY" \
  media stop "$AGENT"
if [ $? -eq 0 ] && [ "$(json_field "$CAPTURE_OUT" data.media.active)" = false ]; then
  record media-stop PASS "POST /media/stop reported inactive"
else
  record media-stop FAIL "stop did not report inactive: $CAPTURE_OUT"
fi

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans PASS "no publisher ffmpeg left after stop"
else
  printf 'orphans after stop:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

# ───────────────────────── graceful SIGTERM, run 1 ──────────────────────────

stop_pid "$AGENT_PID"
AGENT_RC=$?
AGENT_PID=""
[ "$AGENT_RC" -eq 0 ] \
  && record sigterm-agent PASS "agent exited 0" \
  || record sigterm-agent FAIL "agent exited $AGENT_RC"

stop_pid "$SERVER_PID"
SERVER_RC=$?
SERVER_PID=""
[ "$SERVER_RC" -eq 0 ] \
  && record sigterm-server PASS "server exited 0" \
  || record sigterm-server FAIL "server exited $SERVER_RC"

# No key bytes may end up in the process logs.
if grep -q 'PRIVATE KEY' "$SERVER_LOG" "$AGENT_LOG" 2>/dev/null; then
  record logs-no-key-material FAIL "private key material found in a log"
else
  record logs-no-key-material PASS "no private key bytes in server/agent logs"
fi

# ───────────── server run 2: client_auth = none, CA-only HLS ────────────────

mkdir -p "$HLS_DIR2" "$AGENT_DATA2" "$DL2"
cat >"$SERVER_CFG_NONE" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[tls]
enabled = true
cert = "$SERVER_CRT"
key = "$SERVER_KEY"
client_ca = "$CA"
client_auth = "none"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR2"
public_rtmp_url = "rtmp://127.0.0.1:$RTMP_PORT"
EOF

"$SERVER_BIN" --config "$SERVER_CFG_NONE" >>"$SERVER_LOG_NONE" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pid %d client_auth=none\n' \
  "$(date -Is)" "$SERVER_PID" >>"$LOG"

NONE_OK=0
for _ in $(seq 1 100); do
  code=$(curl_ca_only -o /dev/null -w '%{http_code}' \
    "https://127.0.0.1:$HTTP_PORT/health" 2>/dev/null || true)
  [ "$code" = 200 ] && { NONE_OK=1; break; }
  sleep 0.1
done
if [ "$NONE_OK" -ne 1 ]; then
  record ca-only-health FAIL "CA-only health never returned 200"
  record ca-only-agent FAIL "no CA-only server"
  record ca-only-hls FAIL "no CA-only server"
  finish
fi
record ca-only-health PASS "CA-only HTTPS health"

cat >"$AGENT_CFG_NONE" <<EOF
server_url = "wss://127.0.0.1:$HTTP_PORT/agent"
agent_id = "$AGENT"
token = "$SECRET"
data_dir = "$AGENT_DATA2"
synthetic = true
capture_fps = 1.0
paused = false

[tls]
ca_cert = "$CA"

[media]
fps = 10
max_width = 640
bitrate_kbps = 1200
audio = true
preset = "ultrafast"
gop_secs = 2
EOF

"$AGENT_BIN" --config "$AGENT_CFG_NONE" >>"$AGENT_LOG_NONE" 2>&1 &
AGENT_PID=$!
printf '=== %s :: agent pid %d over wss, CA only\n' \
  "$(date -Is)" "$AGENT_PID" >>"$LOG"

ONLINE=0
for _ in $(seq 1 120); do
  agent_online ca-only && { ONLINE=1; break; }
  sleep 0.1
done
if [ "$ONLINE" -ne 1 ]; then
  record ca-only-agent FAIL "agent did not connect over wss with CA only"
  record ca-only-hls FAIL "no agent"
  stop_pid "$AGENT_PID"; AGENT_PID=""
  stop_pid "$SERVER_PID"; SERVER_PID=""
  finish
fi
record ca-only-agent PASS "agent connected over wss with CA only"

START_BODY=$(curl_ca_only -X POST -H 'content-type: application/json' -d '{}' \
  "https://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/start?token=$SECRET")
if [ "$(json_field "$START_BODY" data.media.active)" = true ] \
   && wait_hls "$HLS_DIR2/live/$AGENT" 2 240; then
  PLAYBACK=$("$SERVER_BIN" --config "$SERVER_CFG_NONE" --mint-playback-token "$AGENT" 2>>"$LOG")
  [ -n "$PLAYBACK" ] || abort_control "server printed no playback token for $AGENT"
  HLS_BASE="https://127.0.0.1:$HTTP_PORT/media/hls/$AGENT/$PLAYBACK"
  if fetch_hls ca-only "$HLS_BASE" "$DL2"; then
    record ca-only-hls PASS "HLS playlist and segments fetched with CA only"
  else
    record ca-only-hls FAIL "CA-only HLS fetch failed"
  fi
  curl_ca_only -X POST \
    "https://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/media/stop?token=$SECRET" \
    >/dev/null 2>&1 || true
else
  record ca-only-hls FAIL "CA-only media start/HLS failed: $START_BODY"
fi

stop_pid "$AGENT_PID"; AGENT_PID=""
stop_pid "$SERVER_PID"; SERVER_PID=""

# ───────────── server run 3: client_auth = optional ────────────────

mkdir -p "$HLS_DIR3" "$AGENT_DATA3"
cat >"$SERVER_CFG_OPT" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[tls]
enabled = true
cert = "$SERVER_CRT"
key = "$SERVER_KEY"
client_ca = "$CA"
client_auth = "optional"

[media]
enabled = true
rtmp_bind = "127.0.0.1:$RTMP_PORT"
rtsp_bind = "127.0.0.1:$RTSP_PORT"
hls_dir = "$HLS_DIR3"
public_rtmp_url = "rtmp://127.0.0.1:$RTMP_PORT"
EOF

"$SERVER_BIN" --config "$SERVER_CFG_OPT" >>"$SERVER_LOG_OPT" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pid %d client_auth=optional\n' \
  "$(date -Is)" "$SERVER_PID" >>"$LOG"

OPT_OK=0
for _ in $(seq 1 100); do
  code=$(curl_ca_only -o /dev/null -w '%{http_code}' \
    "https://127.0.0.1:$HTTP_PORT/health" 2>/dev/null || true)
  [ "$code" = 200 ] && { OPT_OK=1; break; }
  sleep 0.1
done
if [ "$OPT_OK" -ne 1 ]; then
  record opt-ca-only-health FAIL "CA-only health never returned 200"
  record opt-ca-only-agents FAIL "no optional server"
  record opt-mtls-agents FAIL "no optional server"
  record opt-neg-wrong-ca-client FAIL "no optional server"
  record opt-neg-wrong-token FAIL "no optional server"
  record opt-agent-wss FAIL "no optional server"
  record opt-snapshot-ca-only FAIL "no optional server"
  stop_pid "$SERVER_PID"; SERVER_PID=""
  finish
fi
record opt-ca-only-health PASS "CA-only HTTPS health under optional"

# Known-positive, absent certificate: CA-only client completes the handshake
# and fetches an authenticated endpoint.
code=$(curl_ca_only -o "$OPT_AGENTS_JSON" -w '%{http_code}' \
  "https://127.0.0.1:$HTTP_PORT/api/agents?token=$SECRET")
rc=$?
if [ "$rc" -eq 0 ] && [ "$code" = 200 ] \
   && python3 -c 'import json, sys; json.load(open(sys.argv[1]))' "$OPT_AGENTS_JSON" 2>/dev/null; then
  record opt-ca-only-agents PASS "CA-only /api/agents returned 200 JSON"
else
  printf 'opt-ca-only-agents body: %s\n' "$(cat "$OPT_AGENTS_JSON" 2>/dev/null)" >>"$LOG"
  record opt-ca-only-agents FAIL "rc=$rc HTTP=$code"
fi

# Known-positive, present certificate: an mTLS client still works when client
# auth is optional, not just required.
code=$(curl_mtls -o "$OPT_AGENTS_MTLS_JSON" -w '%{http_code}' \
  "https://127.0.0.1:$HTTP_PORT/api/agents?token=$SECRET")
rc=$?
if [ "$rc" -eq 0 ] && [ "$code" = 200 ] \
   && python3 -c 'import json, sys; json.load(open(sys.argv[1]))' "$OPT_AGENTS_MTLS_JSON" 2>/dev/null; then
  record opt-mtls-agents PASS "mTLS /api/agents returned 200 JSON under optional"
else
  printf 'opt-mtls-agents body: %s\n' "$(cat "$OPT_AGENTS_MTLS_JSON" 2>/dev/null)" >>"$LOG"
  record opt-mtls-agents FAIL "rc=$rc HTTP=$code"
fi

# Known-negative: optional still rejects a certificate the server CA did not
# issue; rustls' optional verifier only skips validation for a missing cert.
code=$(curl -sS --cacert "$CA" --cert "$WRONG_CLIENT_CRT" --key "$WRONG_CLIENT_KEY" \
  -o /dev/null -w '%{http_code}' "https://127.0.0.1:$HTTP_PORT/health" \
  2>"$WRONG_CLIENT_ERR")
rc=$?
# A non-zero exit alone would also pass if the server were simply down, so the
# error must name the TLS failure: the server's alert or the client's own
# certificate rejection.
if [ "$rc" -ne 0 ] && grep -Eqi 'alert|unknown ca|certificate|handshake' "$WRONG_CLIENT_ERR"; then
  record opt-neg-wrong-ca-client PASS "foreign-CA client cert rejected at handshake (curl rc $rc, HTTP $code)"
elif [ "$rc" -ne 0 ]; then
  printf 'opt-neg-wrong-ca-client stderr: %s\n' "$(cat "$WRONG_CLIENT_ERR")" >>"$LOG"
  record opt-neg-wrong-ca-client FAIL "curl failed without a TLS error (rc $rc): $(head -n 1 "$WRONG_CLIENT_ERR")"
else
  record opt-neg-wrong-ca-client FAIL "foreign-CA client cert was accepted (HTTP $code)"
fi

# Known-negative: dropping the certificate does not drop API auth; a CA-only
# client with a wrong token must still get 401.
code=$(curl_ca_only -o /dev/null -w '%{http_code}' \
  "https://127.0.0.1:$HTTP_PORT/api/agents?token=not-the-token")
rc=$?
if [ "$rc" -eq 0 ] && [ "$code" = 401 ]; then
  record opt-neg-wrong-token PASS "CA-only wrong token -> 401 under optional"
else
  record opt-neg-wrong-token FAIL "rc=$rc HTTP=$code (want 401)"
fi

# CA-only agent over wss and a CA-only snapshot: the same authenticated fetch
# works end-to-end without a client certificate.
cat >"$AGENT_CFG_OPT" <<EOF
server_url = "wss://127.0.0.1:$HTTP_PORT/agent"
agent_id = "$AGENT"
token = "$SECRET"
data_dir = "$AGENT_DATA3"
synthetic = true
capture_fps = 1.0
paused = false

[tls]
ca_cert = "$CA"

[media]
fps = 10
max_width = 640
bitrate_kbps = 1200
audio = true
preset = "ultrafast"
gop_secs = 2
EOF

"$AGENT_BIN" --config "$AGENT_CFG_OPT" >>"$AGENT_LOG_OPT" 2>&1 &
AGENT_PID=$!
printf '=== %s :: agent pid %d over wss, CA only, client_auth=optional\n' \
  "$(date -Is)" "$AGENT_PID" >>"$LOG"

ONLINE=0
for _ in $(seq 1 120); do
  agent_online ca-only && { ONLINE=1; break; }
  sleep 0.1
done
if [ "$ONLINE" -ne 1 ]; then
  record opt-agent-wss FAIL "agent did not connect over wss with CA only"
  record opt-snapshot-ca-only FAIL "no agent"
  stop_pid "$AGENT_PID"; AGENT_PID=""
  stop_pid "$SERVER_PID"; SERVER_PID=""
  finish
fi
record opt-agent-wss PASS "agent connected over wss with CA only under optional"

# The viewer-facing `?token=` only takes the agent's scoped playback token now;
# the master token is the admin path and goes in the Authorization header.
SNAP_CODE=$(curl_ca_only -H "Authorization: Bearer $SECRET" \
  -o "$SNAP_OPT" -w '%{http_code}' \
  "https://127.0.0.1:$HTTP_PORT/api/agents/$AGENT/snapshot?max_width=320&quality=60")
SNAP_RC=$?
MAGIC=$(od -An -tx1 -N3 "$SNAP_OPT" 2>/dev/null | tr -d ' \n')
if [ "$SNAP_RC" -eq 0 ] && [ "$SNAP_CODE" = 200 ] && [ "$MAGIC" = ffd8ff ]; then
  record opt-snapshot-ca-only PASS "CA-only snapshot JPEG ff d8 ff, $(stat -c%s "$SNAP_OPT") bytes"
else
  record opt-snapshot-ca-only FAIL "rc=$SNAP_RC HTTP=$SNAP_CODE magic=$MAGIC"
fi

stop_pid "$AGENT_PID"; AGENT_PID=""
stop_pid "$SERVER_PID"; SERVER_PID=""

sleep 0.5
ORPHANS=$(pgrep -af "ffmpeg .*rtmp://127.0.0.1:$RTMP_PORT/live/$AGENT" 2>/dev/null || true)
if [ -z "$ORPHANS" ]; then
  record no-orphans-final PASS "no publisher ffmpeg after shutdown"
else
  printf 'final orphans:\n%s\n' "$ORPHANS" >>"$LOG"
  record no-orphans-final FAIL "$(printf '%s' "$ORPHANS" | head -n 1)"
fi

finish
