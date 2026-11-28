# MQTT bridge TLS

The Home Assistant MQTT bridge is plaintext by default (`[mqtt].tls = false`)
so existing setups are unchanged. `[mqtt].tls = true` connects over TLS
(`mqtts`) using rustls; the system trust store is the default root, a private
CA replaces it when `ca_file` is set, and `client_cert`/`client_key` add mTLS.

## Keys

| Key | Default | Meaning |
|---|---|---|
| `tls` | `false` | Connect over TLS; `false` keeps plaintext MQTT |
| `ca_file` | unset | PEM CA used to verify the broker. Replaces the system trust store |
| `client_cert` | unset | PEM client certificate for brokers requiring mTLS |
| `client_key` | unset | PEM private key for `client_cert` |

Validation: `tls = false` with any of the TLS paths set is a config error;
`client_cert` and `client_key` must be set together; a missing or invalid
file fails at startup with the key named (never a silent retry loop).

`ca_file` **replaces** the system roots. Point it at the issuing CA when the
broker certificate comes from a private CA; leave it unset to verify against
the public trust store (e.g. a Let's Encrypt broker).

## Mosquitto

TLS listener with a private CA:

```conf
# /etc/mosquitto/conf.d/screen-spy-tls.conf
listener 8883
allow_anonymous true            # or use password_file as in home-assistant.md
cafile   /etc/mosquitto/ca.crt
certfile /etc/mosquitto/server.crt
keyfile  /etc/mosquitto/server.key
```

mTLS (broker requires a client certificate):

```conf
listener 8884
allow_anonymous true
cafile      /etc/mosquitto/ca.crt
certfile    /etc/mosquitto/server.crt
keyfile     /etc/mosquitto/server.key
require_certificate true
```

The broker certificate must carry the `host` from `[mqtt]` as a SAN: an IP SAN
for an IP literal, a DNS SAN for a hostname. With the `screen-spy pki` helper,
a loopback/IP broker is covered by `--san-ip`:

```sh
screen-spy pki init-ca --name ca
screen-spy pki issue --name server --ca ca --server \
  --san broker.lan --san-ip 192.168.0.10
```

## Server configuration

Private CA, no client certificate:

```toml
[mqtt]
enabled = true
host = "broker.lan"
port = 8883
tls = true
ca_file = "/etc/screen-spy/mqtt-ca.crt"
```

mTLS:

```toml
[mqtt]
enabled = true
host = "broker.lan"
port = 8884
tls = true
ca_file = "/etc/screen-spy/mqtt-ca.crt"
client_cert = "/etc/screen-spy/mqtt-client.crt"
client_key = "/etc/screen-spy/mqtt-client.key"
```

Public CA, no client certificate (system trust store):

```toml
[mqtt]
enabled = true
host = "mqtt.example.com"
port = 8883
tls = true
```

The bridge never logs the MQTT password, the client key, or the server token;
only the broker host, port, and discovery prefix are logged.

## Limits

- No configurable minimum TLS version: rustls safe defaults (TLS 1.2 + 1.3).
- No ALPN; Mosquitto does not require one.
- Certificate hostname verification uses `[mqtt].host` (SNI from the hostname,
  IP SAN for an IP literal) and cannot be disabled.
