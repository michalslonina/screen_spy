#!/usr/bin/env bash
# End-to-end gate for MQTT bridge TLS (mqtts) and optional mTLS.
#
# Proves, against a real release server, a real synthetic agent, and the
# test-only `mqtt-broker` TLS listener:
#   * the server connects over TLS using [mqtt].ca_file and publishes Home
#     Assistant discovery (observed in the broker's own publish log, not just
#     a completed TCP/TLS connection)
#   * a server configured with a foreign CA is rejected at the handshake
#     (known-negative; the broker logs the failed handshake and never sees a
#     MQTT CONNECT)
#   * a client certificate is accepted when the broker requires one, and a
#     server without a client certificate is rejected
#   * the MQTT password, the client key bytes, and the server token never reach
#     any log
#
# Self-testing controls (a broken harness aborts loudly and never prints PASS):
#   * known-positive: openssl verifies the CA-signed broker certificate
#   * known-negative: openssl rejects a foreign CA
#
# Full command output is appended to ~/.cache/larg-logs/$(date +%F).log. The
# release build runs under ~/.local/bin/mnice.
#
# Exit: 0 = every required item passed; 1 = a required item failed;
#       2/3/4 = environment/control/build failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
SERVER_BIN="$ROOT/target/release/screen-spy-server"
AGENT_BIN="$ROOT/target/release/screen-spy-agent"
CLI_BIN="$ROOT/target/release/screen-spy"
BROKER_BIN="$ROOT/target/release/mqtt-broker"
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
MNICE="$HOME/.local/bin/mnice"

TMP=$(mktemp -d /tmp/screen-spy-mqtt-tls-e2e.XXXXXX)
PKI="$TMP/pki"
WRONG_PKI="$TMP/wrong-pki"
CA="$PKI/ca.crt"
SERVER_CRT="$PKI/server.crt"
SERVER_KEY="$PKI/server.key"
CLIENT_CRT="$PKI/client.crt"
CLIENT_KEY="$PKI/client.key"
WRONG_CA="$WRONG_PKI/wrongca.crt"

BROKER_A_LOG="$TMP/broker-tls.out"
BROKER_B_LOG="$TMP/broker-mtls.out"
SERVER_POS_LOG="$TMP/server-pos.out"
SERVER_WRONG_LOG="$TMP/server-wrong.out"
SERVER_MTLS_LOG="$TMP/server-mtls.out"
SERVER_NOCERT_LOG="$TMP/server-nocert.out"
AGENT_LOG="$TMP/agent.out"
AGENT_DATA="$TMP/agent-data"

POS_CFG="$TMP/server-pos.toml"
WRONG_CFG="$TMP/server-wrong.toml"
MTLS_CFG="$TMP/server-mtls.toml"
NOCERT_CFG="$TMP/server-nocert.toml"
AGENT_CFG="$TMP/agent.toml"

BROKER_A_PID=""
BROKER_B_PID=""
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
  echo "screen-spy MQTT TLS e2e gate"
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
  [ -n "$BROKER_A_PID" ] && kill -TERM "$BROKER_A_PID" 2>/dev/null
  [ -n "$BROKER_B_PID" ] && kill -TERM "$BROKER_B_PID" 2>/dev/null
  [ -n "$BROKER_A_PID" ] && kill -KILL "$BROKER_A_PID" 2>/dev/null
  [ -n "$BROKER_B_PID" ] && kill -KILL "$BROKER_B_PID" 2>/dev/null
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

# wait_log_grep <file> <literal> <tries_100ms>
wait_log_grep() {
  local file=$1 pattern=$2 tries=$3 i=0
  while [ "$i" -lt "$tries" ]; do
    grep -aFq -- "$pattern" "$file" 2>/dev/null && return 0
    sleep 0.1
    i=$((i + 1))
  done
  return 1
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

# ─────────────────────────── environment / build ────────────────────────────

for tool in curl python3 pgrep openssl; do
  command -v "$tool" >/dev/null 2>&1 || {
    echo "$tool not found; cannot run the gate" >&2
    exit 2
  }
done
[ -x "$MNICE" ] || {
  echo "mnice not found at $MNICE; long builds must run under mnice" >&2
  exit 2
}

if ! log_cmd "cargo build --release" \
  bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" cargo build --release \
  || ! log_cmd "cargo build --release -p screen-spy-tests --bin mqtt-broker" \
    bash -c 'cd "$1" && shift && exec "$@"' _ "$ROOT" "$MNICE" \
    cargo build --release -p screen-spy-tests --bin mqtt-broker; then
  echo "build failed; full output in $LOG" >&2
  exit 4
fi
for binary in "$SERVER_BIN" "$AGENT_BIN" "$CLI_BIN" "$BROKER_BIN"; do
  [ -x "$binary" ] || {
    echo "missing binary $binary" >&2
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
capture "pki init wrong CA" "$CLI_BIN" pki init-ca --name wrongca --dir "$WRONG_PKI" \
  || abort_control "could not create the foreign CA"

for f in "$CA" "$SERVER_CRT" "$SERVER_KEY" "$CLIENT_CRT" "$CLIENT_KEY" "$WRONG_CA"; do
  [ -s "$f" ] || abort_control "pki did not write $f"
done

capture "control: openssl verifies the CA-signed broker cert" \
  openssl verify -CAfile "$CA" "$SERVER_CRT"
[ $? -eq 0 ] && printf '%s\n' "$CAPTURE_OUT" | grep -q ': OK' \
  || abort_control "known-positive certificate did not verify: $CAPTURE_OUT"
record control-positive PASS "broker cert verifies against its CA"

capture "control: openssl rejects a foreign CA" \
  openssl verify -CAfile "$CA" "$WRONG_CA"
NEG_RC=$?
[ "$NEG_RC" -ne 0 ] \
  || abort_control "openssl accepted a certificate from a foreign CA"
record control-negative PASS "foreign CA rejected (openssl exit $NEG_RC)"

# ─────────────────────────────── ports / ids ────────────────────────────────

HTTP_PORT=$(pick_port)
MQTT_PORT=$(pick_port)
MQTT_MTLS_PORT=$(pick_port)
while [ "$MQTT_PORT" = "$HTTP_PORT" ] || [ "$MQTT_MTLS_PORT" = "$HTTP_PORT" ] \
   || [ "$MQTT_MTLS_PORT" = "$MQTT_PORT" ]; do
  MQTT_PORT=$(pick_port)
  MQTT_MTLS_PORT=$(pick_port)
done

AGENT="gate-agent-$$"
SECRET="e2e-mqtt-tls-secret-$$"
MQTT_USER="gate-user-$$"
MQTT_PASS="gate-pass-$$"
POS_CLIENT="gate-pos-$$"
WRONG_CLIENT="gate-wrong-$$"
MTLS_CLIENT="gate-mtls-$$"
NOCERT_CLIENT="gate-nocert-$$"
BASE="screen-spy"
mkdir -p "$AGENT_DATA"

# ─────────────── broker A: TLS, server auth only (no client CA) ─────────────

"$BROKER_BIN" --tls "127.0.0.1:$MQTT_PORT" --tls-cert "$SERVER_CRT" \
  --tls-key "$SERVER_KEY" >>"$BROKER_A_LOG" 2>&1 &
BROKER_A_PID=$!
printf '=== %s :: broker A pid %d tls=%d (client auth none)\n' \
  "$(date -Is)" "$BROKER_A_PID" "$MQTT_PORT" >>"$LOG"

if wait_port 127.0.0.1 "$MQTT_PORT" 100; then
  record broker-a-listening PASS "TLS broker on $MQTT_PORT"
else
  record broker-a-listening FAIL "TLS broker did not listen"
  finish
fi
HANDSHAKE_FAIL_A=$(grep -ac 'tls handshake failed' "$BROKER_A_LOG")

# ─────────── run 1: server connects with ca_file, publishes discovery ───────

cat >"$POS_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[mqtt]
enabled = true
host = "127.0.0.1"
port = $MQTT_PORT
username = "$MQTT_USER"
password = "$MQTT_PASS"
client_id = "$POS_CLIENT"
discovery_prefix = "homeassistant"
base_topic = "$BASE"
snapshot_interval_secs = 0
tls = true
ca_file = "$CA"
EOF

"$SERVER_BIN" --config "$POS_CFG" >>"$SERVER_POS_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server pos pid %d http=%d mqtt=%d\n' \
  "$(date -Is)" "$SERVER_PID" "$HTTP_PORT" "$MQTT_PORT" >>"$LOG"

HTTP_OK=0
for _ in $(seq 1 100); do
  code=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$HTTP_PORT/health")
  [ "$code" = 200 ] && { HTTP_OK=1; break; }
  sleep 0.1
done
if [ "$HTTP_OK" -ne 1 ]; then
  record server-pos-listening FAIL "HTTP health never returned 200"
  finish
fi

cat >"$AGENT_CFG" <<EOF
server_url = "ws://127.0.0.1:$HTTP_PORT/agent"
agent_id = "$AGENT"
token = "$SECRET"
data_dir = "$AGENT_DATA"
synthetic = true
capture_fps = 1.0
paused = false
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

if wait_log_grep "$BROKER_A_LOG" "connected as $POS_CLIENT" 100; then
  record tls-connect PASS "server connected over TLS as $POS_CLIENT"
else
  record tls-connect FAIL "broker never saw $POS_CLIENT connect"
fi

if wait_log_grep "$BROKER_A_LOG" "publish topic=homeassistant/" 100; then
  DISCOVERY=$(grep -ac 'publish topic=homeassistant/' "$BROKER_A_LOG")
  record tls-discovery PASS "$DISCOVERY HA discovery publish(es) observed by the broker"
else
  record tls-discovery FAIL "no HA discovery published over TLS"
fi

stop_pid "$AGENT_PID"; AGENT_PID=""
stop_pid "$SERVER_PID"; SERVER_PID=""

# ─────────────── known-negative: a foreign CA is rejected ───────────────────

cat >"$WRONG_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[mqtt]
enabled = true
host = "127.0.0.1"
port = $MQTT_PORT
client_id = "$WRONG_CLIENT"
discovery_prefix = "homeassistant"
base_topic = "$BASE"
snapshot_interval_secs = 0
tls = true
ca_file = "$WRONG_CA"
EOF

"$SERVER_BIN" --config "$WRONG_CFG" >>"$SERVER_WRONG_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server wrong-ca pid %d\n' "$(date -Is)" "$SERVER_PID" >>"$LOG"

sleep 3
WRONG_CONNECTED=$(grep -ac "connected as $WRONG_CLIENT" "$BROKER_A_LOG")
HANDSHAKE_FAIL_AFTER=$(grep -ac 'tls handshake failed' "$BROKER_A_LOG")
if [ "$WRONG_CONNECTED" -eq 0 ] && [ "$HANDSHAKE_FAIL_AFTER" -gt "$HANDSHAKE_FAIL_A" ]; then
  record neg-wrong-ca PASS "broker saw a failed handshake, never $WRONG_CLIENT"
else
  record neg-wrong-ca FAIL "connected=$WRONG_CONNECTED handshake-failures=${HANDSHAKE_FAIL_A}->${HANDSHAKE_FAIL_AFTER}"
fi
grep -aq 'mqtt event loop failed' "$SERVER_WRONG_LOG" \
  && record neg-wrong-ca-server PASS "wrong-CA server logged a connection failure" \
  || record neg-wrong-ca-server FAIL "wrong-CA server log shows no connection failure"

stop_pid "$SERVER_PID"; SERVER_PID=""

# ─────────── broker B: TLS + client-certificate authentication ──────────────

"$BROKER_BIN" --tls "127.0.0.1:$MQTT_MTLS_PORT" --tls-cert "$SERVER_CRT" \
  --tls-key "$SERVER_KEY" --tls-client-ca "$CA" >>"$BROKER_B_LOG" 2>&1 &
BROKER_B_PID=$!
printf '=== %s :: broker B pid %d tls=%d (client auth required)\n' \
  "$(date -Is)" "$BROKER_B_PID" "$MQTT_MTLS_PORT" >>"$LOG"

if wait_port 127.0.0.1 "$MQTT_MTLS_PORT" 100; then
  record broker-b-listening PASS "mTLS broker on $MQTT_MTLS_PORT"
else
  record broker-b-listening FAIL "mTLS broker did not listen"
  finish
fi
HANDSHAKE_FAIL_B=$(grep -ac 'tls handshake failed' "$BROKER_B_LOG")

# ─────────── run 3a: client certificate accepted when required ──────────────

cat >"$MTLS_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[mqtt]
enabled = true
host = "127.0.0.1"
port = $MQTT_MTLS_PORT
client_id = "$MTLS_CLIENT"
discovery_prefix = "homeassistant"
base_topic = "$BASE"
snapshot_interval_secs = 0
tls = true
ca_file = "$CA"
client_cert = "$CLIENT_CRT"
client_key = "$CLIENT_KEY"
EOF

"$SERVER_BIN" --config "$MTLS_CFG" >>"$SERVER_MTLS_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server mtls pid %d\n' "$(date -Is)" "$SERVER_PID" >>"$LOG"

cat >"$AGENT_CFG" <<EOF
server_url = "ws://127.0.0.1:$HTTP_PORT/agent"
agent_id = "$AGENT"
token = "$SECRET"
data_dir = "$AGENT_DATA"
synthetic = true
capture_fps = 1.0
paused = false
EOF

"$AGENT_BIN" --config "$AGENT_CFG" >>"$AGENT_LOG" 2>&1 &
AGENT_PID=$!
printf '=== %s :: agent pid %d (mTLS run)\n' "$(date -Is)" "$AGENT_PID" >>"$LOG"

ONLINE=0
for _ in $(seq 1 100); do
  agent_online && { ONLINE=1; break; }
  sleep 0.1
done
if [ "$ONLINE" -ne 1 ]; then
  record mtls-agent-online FAIL "agent did not appear in /api/agents"
  finish
fi

if wait_log_grep "$BROKER_B_LOG" "connected as $MTLS_CLIENT" 100; then
  record mtls-connect PASS "server connected with a client certificate"
else
  record mtls-connect FAIL "broker never saw $MTLS_CLIENT connect"
fi

if wait_log_grep "$BROKER_B_LOG" "publish topic=homeassistant/" 100; then
  DISCOVERY_B=$(grep -ac 'publish topic=homeassistant/' "$BROKER_B_LOG")
  record mtls-discovery PASS "$DISCOVERY_B HA discovery publish(es) over mTLS"
else
  record mtls-discovery FAIL "no HA discovery published over mTLS"
fi

stop_pid "$AGENT_PID"; AGENT_PID=""
stop_pid "$SERVER_PID"; SERVER_PID=""

# ─────── known-negative: absent client certificate is rejected ──────────────

cat >"$NOCERT_CFG" <<EOF
bind = "127.0.0.1:$HTTP_PORT"
token = "$SECRET"

[mqtt]
enabled = true
host = "127.0.0.1"
port = $MQTT_MTLS_PORT
client_id = "$NOCERT_CLIENT"
discovery_prefix = "homeassistant"
base_topic = "$BASE"
snapshot_interval_secs = 0
tls = true
ca_file = "$CA"
EOF

"$SERVER_BIN" --config "$NOCERT_CFG" >>"$SERVER_NOCERT_LOG" 2>&1 &
SERVER_PID=$!
printf '=== %s :: server nocert pid %d\n' "$(date -Is)" "$SERVER_PID" >>"$LOG"

sleep 3
NOCERT_CONNECTED=$(grep -ac "connected as $NOCERT_CLIENT" "$BROKER_B_LOG")
HANDSHAKE_FAIL_AFTER=$(grep -ac 'tls handshake failed' "$BROKER_B_LOG")
if [ "$NOCERT_CONNECTED" -eq 0 ] && [ "$HANDSHAKE_FAIL_AFTER" -gt "$HANDSHAKE_FAIL_B" ]; then
  record neg-no-client-cert PASS "broker rejected the cert-less client"
else
  record neg-no-client-cert FAIL "connected=$NOCERT_CONNECTED handshake-failures=${HANDSHAKE_FAIL_B}->${HANDSHAKE_FAIL_AFTER}"
fi

stop_pid "$SERVER_PID"; SERVER_PID=""

# ─────────────────────────── no secrets in any log ──────────────────────────

LEAKS=$(grep -a -l -F -e "$SECRET" -e "$MQTT_PASS" -e 'PRIVATE KEY' \
  "$LOG" "$BROKER_A_LOG" "$BROKER_B_LOG" "$SERVER_POS_LOG" \
  "$SERVER_WRONG_LOG" "$SERVER_MTLS_LOG" "$SERVER_NOCERT_LOG" "$AGENT_LOG" \
  2>/dev/null || true)
if [ -z "$LEAKS" ]; then
  record no-secrets PASS "no token/password/client-key bytes in any log"
else
  printf 'leaking files:\n%s\n' "$LEAKS" >>"$LOG"
  record no-secrets FAIL "secret material in $(printf '%s' "$LEAKS" | head -n 1)"
fi

finish
