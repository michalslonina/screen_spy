#!/usr/bin/env python3
"""Minimal MQTT 3.1.1 client for scripts/ha-mqtt-e2e.sh.

The gate must not depend on mosquitto clients or any external service, so this
speaks just enough raw MQTT: CONNECT/CONNACK, SUBSCRIBE/SUBACK, PUBLISH QoS 0,
and DISCONNECT. It is a test tool, not a general client.

Subcommands:
  collect    subscribe to filters, write each payload to <out>/msg-NNNNN.bin
             and a manifest.tsv row (seq, topic, retain, size, file)
  pub        publish one message and exit
  pubwait    subscribe before publishing, then wait for a matching payload
  authcheck  exit 0 when the broker rejects the supplied credentials
"""

import argparse
import json
import os
import select
import socket
import sys
import time


def enc_len(length):
    out = bytearray()
    while True:
        byte = length % 128
        length //= 128
        if length:
            byte |= 0x80
        out.append(byte)
        if not length:
            return bytes(out)


def enc_str(text):
    data = text.encode("utf-8") if isinstance(text, str) else text
    return len(data).to_bytes(2, "big") + data


def packet(first, body):
    return bytes([first]) + enc_len(len(body)) + body


def read_exact(sock, count):
    data = b""
    while len(data) < count:
        chunk = sock.recv(count - len(data))
        if not chunk:
            raise ConnectionError("connection closed")
        data += chunk
    return data


def read_packet(sock):
    first = read_exact(sock, 1)[0]
    length = 0
    multiplier = 1
    while True:
        byte = read_exact(sock, 1)[0]
        length += (byte & 0x7F) * multiplier
        if not byte & 0x80:
            break
        multiplier *= 128
        if multiplier > 128**3:
            raise ConnectionError("malformed remaining length")
    return first, read_exact(sock, length)


def dec_str(buf, pos):
    length = int.from_bytes(buf[pos : pos + 2], "big")
    start = pos + 2
    return buf[start : start + length].decode("utf-8", "replace"), start + length


def open_connection(args):
    sock = socket.create_connection((args.host, args.port), timeout=args.timeout)
    sock.settimeout(args.timeout)
    flags = 0x02  # clean session
    if args.username:
        flags |= 0x80
    if args.password:
        flags |= 0x40
    body = enc_str("MQTT") + bytes([4, flags]) + (30).to_bytes(2, "big")
    body += enc_str(args.client_id)
    if args.username:
        body += enc_str(args.username)
    if args.password:
        body += enc_str(args.password)
    sock.sendall(packet(0x10, body))
    first, ack = read_packet(sock)
    if first >> 4 != 2 or len(ack) < 2:
        raise ConnectionError("no CONNACK")
    return sock, ack[1]


def subscribe(sock, filters, packet_id=1):
    body = packet_id.to_bytes(2, "big")
    for filt in filters:
        body += enc_str(filt) + b"\x00"
    sock.sendall(packet(0x82, body))
    while True:
        first, _ = read_packet(sock)
        if first >> 4 == 9:  # SUBACK
            return


def publish(sock, topic, payload, retain=False):
    body = enc_str(topic) + payload.encode("utf-8")
    sock.sendall(packet(0x30 | (1 if retain else 0), body))


def decode_publish(first, body):
    qos = (first >> 1) & 0x03
    retain = bool(first & 0x01)
    topic, pos = dec_str(body, 0)
    if qos:
        pos += 2  # packet id
    return topic, body[pos:], retain


def json_matches(text, spec):
    path, _, expected = spec.partition("=")
    try:
        value = json.loads(text)
    except ValueError:
        return False
    for key in path.split("."):
        if not isinstance(value, dict):
            return False
        value = value.get(key)
    if isinstance(value, bool):
        value = "true" if value else "false"
    elif value is None:
        value = "null"
    else:
        value = str(value)
    return value == expected


def payload_matches(text, args):
    if args.contains and args.contains not in text:
        return False
    if args.expect_json and not json_matches(text, args.expect_json):
        return False
    return True


def disconnect(sock):
    try:
        sock.sendall(packet(0xE0, b""))
    except OSError:
        pass
    sock.close()


def cmd_collect(args):
    sock, code = open_connection(args)
    if code != 0:
        print(f"CONNACK rc={code}", file=sys.stderr)
        return 1
    subscribe(sock, args.filter)
    os.makedirs(args.out, exist_ok=True)
    manifest_path = os.path.join(args.out, "manifest.tsv")
    count = 0
    deadline = time.monotonic() + args.seconds
    with open(manifest_path, "a", encoding="utf-8") as manifest:
        try:
            while count < args.max:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                ready, _, _ = select.select([sock], [], [], remaining)
                if not ready:
                    break
                first, body = read_packet(sock)
                if first >> 4 != 3:  # PUBLISH only
                    continue
                topic, payload, retain = decode_publish(first, body)
                name = f"msg-{count:05d}.bin"
                with open(os.path.join(args.out, name), "wb") as handle:
                    handle.write(payload)
                manifest.write(
                    "{}\t{}\t{}\t{}\t{}\n".format(
                        count, topic, 1 if retain else 0, len(payload), name
                    )
                )
                manifest.flush()
                os.fsync(manifest.fileno())
                count += 1
        finally:
            disconnect(sock)
    print(f"collected {count} messages", file=sys.stderr)
    return 0 if count >= args.min else 1


def cmd_pub(args):
    sock, code = open_connection(args)
    if code != 0:
        print(f"CONNACK rc={code}", file=sys.stderr)
        return 1
    publish(sock, args.topic, args.payload, args.retain)
    disconnect(sock)
    return 0


def cmd_pubwait(args):
    sock, code = open_connection(args)
    if code != 0:
        print(f"CONNACK rc={code}", file=sys.stderr)
        return 1
    subscribe(sock, args.filter)
    if args.topic:
        publish(sock, args.topic, args.payload, args.retain)
    deadline = time.monotonic() + args.seconds
    try:
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return 1
            ready, _, _ = select.select([sock], [], [], remaining)
            if not ready:
                return 1
            first, body = read_packet(sock)
            if first >> 4 != 3:
                continue
            _, payload, _ = decode_publish(first, body)
            text = payload.decode("utf-8", "replace")
            if not payload_matches(text, args):
                continue
            sys.stdout.write(text + "\n")
            return 0
    finally:
        disconnect(sock)


def cmd_authcheck(args):
    try:
        sock, code = open_connection(args)
    except (OSError, ConnectionError) as err:
        print(f"connection refused: {err}", file=sys.stderr)
        return 0
    sock.close()
    if code == 0:
        print("broker accepted bad credentials", file=sys.stderr)
        return 1
    print(f"broker rejected credentials (rc={code})", file=sys.stderr)
    return 0


def add_common(parser, default_client):
    parser.add_argument("--host", default="127.0.0.1")
    parser.add_argument("--port", type=int, default=1883)
    parser.add_argument("--username", default="")
    parser.add_argument("--password", default="")
    parser.add_argument("--client-id", default=default_client)
    parser.add_argument("--timeout", type=float, default=5.0)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)
    suffix = f"{os.getpid()}-{int(time.time() * 1000) % 100000}"

    collect = sub.add_parser("collect")
    add_common(collect, f"gate-collect-{suffix}")
    collect.add_argument("--filter", action="append", required=True)
    collect.add_argument("--out", required=True)
    collect.add_argument("--seconds", type=float, default=5.0)
    collect.add_argument("--min", type=int, default=0)
    collect.add_argument("--max", type=int, default=1000)
    collect.set_defaults(func=cmd_collect)

    pub = sub.add_parser("pub")
    add_common(pub, f"gate-pub-{suffix}")
    pub.add_argument("--topic", required=True)
    pub.add_argument("--payload", default="")
    pub.add_argument("--retain", action="store_true")
    pub.set_defaults(func=cmd_pub)

    pubwait = sub.add_parser("pubwait")
    add_common(pubwait, f"gate-pubwait-{suffix}")
    pubwait.add_argument("--filter", action="append", required=True)
    pubwait.add_argument("--topic")
    pubwait.add_argument("--payload", default="")
    pubwait.add_argument("--retain", action="store_true")
    pubwait.add_argument("--contains")
    pubwait.add_argument("--expect-json")
    pubwait.add_argument("--seconds", type=float, default=10.0)
    pubwait.set_defaults(func=cmd_pubwait)

    authcheck = sub.add_parser("authcheck")
    add_common(authcheck, f"gate-auth-{suffix}")
    authcheck.set_defaults(func=cmd_authcheck)

    args = parser.parse_args()
    return args.func(args)


if __name__ == "__main__":
    sys.exit(main())
