#!/usr/bin/env bash
# Build the three shipped binaries once (`--profile dist`) and stage the
# per-format trees under packaging/stage/.
#
#     scripts/package-build.sh [VERSION]
#
# Run from the repo root. The binaries are compiled inside the Ubuntu 24.04
# image (the compatibility floor) and the trees are staged on the host, so the
# 0640/0750 entries stay owned by — and readable to — the caller that tars them.
# A local run and the CI `build` job are the same path. VERSION defaults to the
# workspace version in Cargo.toml.
set -euo pipefail
umask 022

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
if [ "$(pwd -P)" != "$root" ]; then
    echo "package-build: run from the repo root ($root)" >&2
    exit 1
fi
if [ ! -f "$root/Cargo.toml" ] || [ ! -d "$root/crates" ] || [ ! -d "$root/packaging" ]; then
    echo "package-build: not a screen_spy checkout at $root" >&2
    exit 1
fi

image=screen-spy-build:24.04

# Inside the image: compile only and exit. The re-entering host invocation
# stages the trees below; staging here would leave them root-owned and the
# 0640/0750 entries unreadable to the non-root caller.
if [ -e /.dockerenv ]; then
    target=${CARGO_TARGET_DIR:-$root/target}
    cargo build --profile dist --locked \
        --features screen-spy-server/webrtc \
        --bin screen-spy-server \
        --bin screen-spy \
        --bin screen-spy-agent
    exit 0
fi

version=${1:-}
if [ -z "$version" ]; then
    tag=$(git describe --tags --exact-match --match 'v*' 2>/dev/null || true)
    if [ -n "$tag" ]; then
        version=${tag#v}
    else
        base=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
        version="$base~git$(git rev-parse --short HEAD)"
    fi
fi

docker build -f "$root/packaging/ubuntu-24.04.Dockerfile" -t "$image" "$root"
# A separate target dir: the container runs as root, so its CARGO_TARGET_DIR and
# cache files would land root-owned. Keeping them in target/dist-cache means a
# later `cargo build` on the host never meets a write-protected bookkeeping file.
target=${CARGO_TARGET_DIR:-$root/target/dist-cache}
mkdir -p "$target"
docker run --rm \
    -v "$root:/src" -v "$target:/target" -w /src \
    -e CARGO_TARGET_DIR=/target \
    "$image" \
    /src/scripts/package-build.sh

echo "version: $version"

for bin in screen-spy-server screen-spy screen-spy-agent; do
    [ -x "$target/dist/$bin" ] || {
        echo "package-build: missing binary $target/dist/$bin" >&2
        exit 1
    }
done

stage=$root/packaging/stage
rm -rf "$stage"
mkdir -p "$stage"

# server tree
mkdir -p "$stage/server"
install -Dm755 "$target/dist/screen-spy-server" "$stage/server/usr/bin/screen-spy-server"
install -Dm644 "$root/packaging/system/screen-spy-server.service" \
    "$stage/server/usr/lib/systemd/system/screen-spy-server.service"
install -d "$stage/server/etc"
install -d -m750 "$stage/server/etc/screen-spy"
install -m640 "$root/packaging/system/server.toml.example" \
    "$stage/server/etc/screen-spy/server.toml"
install -Dm644 "$root/packaging/system/screen-spy.conf" \
    "$stage/server/usr/lib/sysusers.d/screen-spy.conf"
install -d "$stage/server/var/lib"
install -d -m750 "$stage/server/var/lib/screen-spy"

# cli tree
mkdir -p "$stage/cli"
install -Dm755 "$target/dist/screen-spy" "$stage/cli/usr/bin/screen-spy"

# agent tree
mkdir -p "$stage/agent"
install -Dm755 "$target/dist/screen-spy-agent" "$stage/agent/usr/bin/screen-spy-agent"
install -Dm644 "$root/packaging/system/screen-spy-agent.service" \
    "$stage/agent/usr/lib/systemd/user/screen-spy-agent.service"

for tree in server cli agent; do
    echo "== $tree =="
    (cd "$stage/$tree" && find . -printf '%m %p\n' | sort)
done
