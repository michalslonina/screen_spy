#!/usr/bin/env bash
# Smoke test for the Home Assistant add-on image.
#
# Builds the amd64 image from home-assistant-addon/Dockerfile, starts it the
# way Supervisor would (a /data bind mount holding options.json), and checks:
#   * the server answers /health with 200 (known-positive control)
#   * an unknown route answers 404, not 200 (known-negative control)
#   * /data/token and /data/server.toml are created 0600
#   * the master token never appears in the container log
#   * with media_enabled, the RTMP and RTSP ports are listening
#
# Full output is appended to ~/.cache/larg-logs/$(date +%F).log.
#
# Exit: 0 = all items passed; 1 = a check failed; 2 = environment failure.

set -u
set -o pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
LOG_DIR="$HOME/.cache/larg-logs"
mkdir -p "$LOG_DIR"
LOG="$LOG_DIR/$(date +%F).log"
IMAGE=${ADDON_IMAGE:-screen-spy-addon:smoke}
NAME=addon-smoke-$$
DATA=$(mktemp -d /tmp/screen-spy-addon-smoke.XXXXXX)
FAILED=0

cleanup() {
    docker rm -f "$NAME" >/dev/null 2>&1 || true
    rm -rf "$DATA"
}
trap cleanup EXIT

check() {
    local label=$1 expected=$2 actual=$3
    if [[ "$actual" == "$expected" ]]; then
        echo "PASS  $label ($actual)"
    else
        echo "FAIL  $label (expected $expected, got $actual)"
        FAILED=1
    fi
}

command -v docker >/dev/null || { echo "docker is required" >&2; exit 2; }

{
    echo "=== addon-smoke $(date -Is) image=$IMAGE ==="
    echo "--- build ---"
    docker build -f "$ROOT/home-assistant-addon/Dockerfile" -t "$IMAGE" "$ROOT"
} 2>&1 | tee -a "$LOG" | grep -E 'error|ERROR|naming to|DONE 0\.' | tail -5

write_options() {
    jq -n --argjson media "$1" '{
        token: "",
        http_port: 8787,
        log_level: "info",
        mqtt_enabled: false,
        snapshot_interval: 0,
        media_enabled: $media,
        public_rtsp_url: "",
        public_rtmp_url: "",
        webrtc_enabled: false,
        webrtc_bind_ip: ""
    }' >"$DATA/options.json"
}

run_addon() {
    docker run -d --name "$NAME" --network host -v "$DATA:/data" "$IMAGE" >/dev/null
    for _ in $(seq 1 30); do
        [[ "$(docker inspect -f '{{.State.Running}}' "$NAME" 2>/dev/null)" == "true" ]] && break
        sleep 1
    done
    for _ in $(seq 1 30); do
        health=$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8787/health || true)
        [[ "$health" == "200" ]] && break
        sleep 1
    done
}

write_options false
run_addon
{
    echo "--- logs ---"
    docker logs "$NAME" 2>&1
} | tee -a "$LOG" | tail -5

check health 200 "${health:-000}"
check "unknown route is 404" 404 "$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:8787/definitely-not-a-route)"
check "token is 0600" 600 "$(stat -c %a "$DATA/token" 2>/dev/null)"
check "server.toml is 0600" 600 "$(stat -c %a "$DATA/server.toml" 2>/dev/null)"

# The container writes these as root, 0600; read through Docker rather than
# through this uid, and never let an unreadable token pass as "no leak".
token=$(docker exec "$NAME" cat /data/token 2>/dev/null)
if [[ -z "$token" ]]; then
    echo "FAIL  could not read /data/token from the container"
    FAILED=1
elif docker logs "$NAME" 2>&1 | grep -Fq "$token"; then
    echo "FAIL  the master token leaked into the log"
    FAILED=1
else
    echo "PASS  the master token is not in the log"
fi

docker rm -f "$NAME" >/dev/null 2>&1 || true

write_options true
run_addon
check health-with-media 200 "${health:-000}"
listening=$(ss -ltnH '( sport = :1935 or sport = :8554 )' | wc -l)
check "RTMP and RTSP listeners" 2 "$listening"
{
    echo "--- media config ---"
    docker exec "$NAME" sed 's/^token = .*/token = "<redacted>"/' /data/server.toml
} 2>&1 | tee -a "$LOG" | head -20

if [[ "$FAILED" -ne 0 ]]; then
    echo "RESULT: FAIL"
    exit 1
fi
echo "RESULT: PASS"
