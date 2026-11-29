#!/usr/bin/with-contenv bashio
# Screen Spy add-on entrypoint.
#
# Translates the add-on options and the Supervisor's MQTT service into
# /data/server.toml, then execs the server. The file is written 0600 and the
# token is never printed: when none is supplied it is generated once and left
# in /data/token for the user to copy out.
#
# Options are read straight from /data/options.json rather than through
# `bashio::config`, which round-trips to the Supervisor API and therefore
# cannot be exercised outside a supervised install.
set -euo pipefail

readonly OPTIONS_FILE=/data/options.json
readonly CONFIG_FILE=/data/server.toml
readonly TOKEN_FILE=/data/token
readonly HLS_DIR=/data/hls

if [[ ! -f "${OPTIONS_FILE}" ]]; then
    bashio::exit.nok "missing ${OPTIONS_FILE}; start this image as a Home Assistant add-on"
fi

option() {
    jq -r --arg key "${1}" '.[$key] // empty' "${OPTIONS_FILE}"
}

option_or() {
    local value
    value=$(option "${1}")
    printf '%s' "${value:-${2}}"
}

option_bool() {
    [[ "$(option "${1}")" == "true" ]]
}

# jq emits a JSON string, and a JSON string is also a valid TOML basic string.
toml_string() {
    jq -Rn --arg value "${1}" '$value'
}

toml_bool() {
    if [[ "${1}" == "true" ]]; then
        printf 'true'
    else
        printf 'false'
    fi
}

# The address viewers and agents use to reach this box. With host networking
# the add-on shares the host's interfaces, so the Supervisor's default
# interface is the LAN address; `hostname -I` is the fallback.
detect_lan_ip() {
    local address=""
    # Supervisor reports IPv4 addresses as CIDR strings in an array.
    address=$(bashio::network.interface "network.default.info" "default" '.ipv4.address[0] // empty' 2>/dev/null) || true
    address="${address%%/*}"
    if [[ -z "${address}" || "${address}" == "null" ]]; then
        address=$(hostname -I 2>/dev/null \
            | tr ' ' '\n' \
            | grep -E '^[0-9]+\.[0-9]+\.[0-9]+\.[0-9]+$' \
            | grep -vE '^127\.|^172\.(1[6-9]|2[0-9]|3[01])\.' \
            | head -n1) || true
    fi
    printf '%s' "${address}"
}

mkdir -p "${HLS_DIR}"
export HOME=/data
umask 077

# --- master token -----------------------------------------------------------
token=$(option token)
if [[ -z "${token}" ]]; then
    if [[ -s "${TOKEN_FILE}" ]]; then
        token=$(cat "${TOKEN_FILE}")
        bashio::log.info "using the master token from ${TOKEN_FILE}"
    else
        token=$(openssl rand -hex 32)
        printf '%s\n' "${token}" > "${TOKEN_FILE}"
        bashio::log.warning \
            "generated a master token in ${TOKEN_FILE}; read it with the File editor or SSH add-on and give it to the agents"
    fi
fi
chmod 0600 "${TOKEN_FILE}" 2>/dev/null || true

# --- MQTT -------------------------------------------------------------------
mqtt_enabled=false
if option_bool mqtt_enabled; then
    if bashio::services.available "mqtt"; then
        mqtt_enabled=true
        mqtt_host=$(bashio::services mqtt 'host')
        mqtt_port=$(bashio::services mqtt 'port')
        mqtt_username=$(bashio::services mqtt 'username' || true)
        mqtt_password=$(bashio::services mqtt 'password' || true)
        # The add-on uses host networking, where the Supervisor's container
        # name for the broker (`core-mosquitto`) does not resolve; the broker's
        # port is published on the host instead.
        if [[ "${mqtt_host}" == "core-mosquitto" ]] ||
            ! getent hosts "${mqtt_host}" >/dev/null 2>&1; then
            mqtt_host=127.0.0.1
        fi
        bashio::log.info "Home Assistant discovery via MQTT at ${mqtt_host}:${mqtt_port}"
    else
        bashio::log.warning \
            "no MQTT service from Supervisor; Home Assistant discovery is off (install the Mosquitto add-on)"
    fi
fi

# --- media ------------------------------------------------------------------
media_enabled=$(option media_enabled)
lan_ip=""
if [[ "${media_enabled}" == "true" ]]; then
    lan_ip=$(detect_lan_ip)
    if [[ -z "${lan_ip}" ]]; then
        bashio::log.warning \
            "could not detect a LAN address; set public_rtsp_url/public_rtmp_url explicitly"
    fi
fi

public_rtsp_url=$(option public_rtsp_url)
if [[ -z "${public_rtsp_url}" && -n "${lan_ip}" ]]; then
    public_rtsp_url="rtsp://${lan_ip}:8554"
fi
public_rtmp_url=$(option public_rtmp_url)
if [[ -z "${public_rtmp_url}" && -n "${lan_ip}" ]]; then
    public_rtmp_url="rtmp://${lan_ip}:1935"
fi

webrtc_bind_ip=$(option webrtc_bind_ip)
if option_bool webrtc_enabled; then
    if [[ -z "${webrtc_bind_ip}" ]]; then
        webrtc_bind_ip="${lan_ip}"
    fi
    if [[ -z "${webrtc_bind_ip}" ]]; then
        bashio::exit.nok \
            "webrtc_enabled is set but no webrtc_bind_ip could be detected; set it to this box's LAN address"
    fi
    bashio::log.info "WHEP sessions will advertise ${webrtc_bind_ip}"
fi

# --- server.toml ------------------------------------------------------------
{
    printf 'bind = "0.0.0.0:%s"\n' "$(option http_port)"
    printf 'token = %s\n' "$(toml_string "${token}")"
    printf '\n[media]\n'
    printf 'enabled = %s\n' "$(toml_bool "${media_enabled}")"
    printf 'hls_dir = %s\n' "$(toml_string "${HLS_DIR}")"
    if [[ -n "${public_rtsp_url}" ]]; then
        printf 'public_rtsp_url = %s\n' "$(toml_string "${public_rtsp_url}")"
    fi
    if [[ -n "${public_rtmp_url}" ]]; then
        printf 'public_rtmp_url = %s\n' "$(toml_string "${public_rtmp_url}")"
    fi
    if option_bool webrtc_enabled; then
        printf 'webrtc_enabled = true\n'
        printf 'webrtc_bind_ip = %s\n' "$(toml_string "${webrtc_bind_ip}")"
    fi
    printf '\n[mqtt]\n'
    printf 'enabled = %s\n' "$(toml_bool "${mqtt_enabled}")"
    if [[ "${mqtt_enabled}" == true ]]; then
        printf 'host = %s\n' "$(toml_string "${mqtt_host}")"
        printf 'port = %s\n' "${mqtt_port}"
        printf 'username = %s\n' "$(toml_string "${mqtt_username}")"
        printf 'password = %s\n' "$(toml_string "${mqtt_password}")"
        printf 'snapshot_interval_secs = %s\n' "$(option_or snapshot_interval 0)"
    fi
} >"${CONFIG_FILE}.tmp"
mv "${CONFIG_FILE}.tmp" "${CONFIG_FILE}"
chmod 0600 "${CONFIG_FILE}"

export RUST_LOG="$(option_or log_level info)"
bashio::log.info "starting screen-spy-server on port $(option http_port)"
exec screen-spy-server --config "${CONFIG_FILE}"
