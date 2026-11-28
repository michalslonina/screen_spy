#!/usr/bin/env bash
# Build one screen-spy .deb from a staged tree.
#
#     packaging/deb/build-deb.sh --package <server|cli|agent> \
#         --version <v> --stage packaging/stage/<pkg> --out <dir>
#
# One invocation per package. The tree is copied verbatim (its 0640/0750/0755
# modes are part of the contract), a DEBIAN/ control directory is added, and
# `dpkg-deb --root-owner-group` builds the archive. The tree comes from
# scripts/package-build.sh; nothing here runs cargo.
#
# `Depends` is *measured*, not guessed. The libc floor is the highest GLIBC_2.x
# symbol version the binary references, and every NEEDED shared library must be
# in the map below — a new one is a build failure, not an install that silently
# misses it. screen-spy-agent additionally depends on ffmpeg (it shells out for
# capture/encoding).
set -eu
umask 022

root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)

package=
version=
stage=
out=$root/dist-deb

usage() {
    sed -n '2,16p' "$0" | sed 's/^# \{0,1\}//'
}

die() {
    echo "build-deb: $*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case $1 in
    --package) package=$2; shift 2 ;;
    --version) version=$2; shift 2 ;;
    --stage) stage=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown argument '$1'" ;;
    esac
done

case $package in
server)
    name=screen-spy-server
    bin=screen-spy-server
    section=net
    synopsis="screen-spy control server"
    body=' Self-hosted control server for screen-spy: brokers capture agents and
 viewer clients, serves the browser live view, REST API and WebSocket, and an
 optional RTSP/RTMP/HLS media plane.'
    ;;
cli)
    name=screen-spy
    bin=screen-spy
    section=utils
    synopsis="screen-spy command-line client"
    body=' Command-line client for a screen-spy server: pair agents, view live
 streams, and drive capture controls from the terminal.'
    ;;
agent)
    name=screen-spy-agent
    bin=screen-spy-agent
    section=utils
    synopsis="screen-spy capture agent"
    body=' Capture agent for screen-spy: captures the screen and audio and streams
 them to a screen-spy control server, archiving long-GOP WebM segments and
 publishing a live view. Requires ffmpeg for encoding.'
    ;;
'') die "--package <server|cli|agent> is required" ;;
*) die "unknown package '$package' (want server|cli|agent)" ;;
esac

[ -n "$version" ] || die "--version is required"
# Debian version characters only. `~` (pre-release) sorts below the release and
# must survive untouched: `0.1.0~gitd6cd4a3` is already a valid version.
case $version in
'' | *[!0-9A-Za-z.+~:-]*) die "invalid Debian version '$version'" ;;
esac

[ -d "$stage" ] || die "no stage directory at '$stage'"
binpath=$stage/usr/bin/$bin
[ -x "$binpath" ] || die "no executable at '$binpath'"

arch=$(dpkg --print-architecture)

# The highest glibc symbol version the binary references. A binary cannot run
# on a glibc older than the one it linked against, so this *is* the floor, and
# it moves the libc6 dependency with it when the baseline image changes.
glibc=$(objdump -T "$binpath" | grep -o 'GLIBC_[0-9]\+\.[0-9]\+' | cut -d_ -f2 | sort -Vu | tail -1)
[ -n "$glibc" ] || die "could not measure the glibc symbol floor from $binpath"

deps="libc6 (>= $glibc)"
needed=$(readelf -d "$binpath" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | sort -u)
for lib in $needed; do
    case $lib in
    # The C library family is one package; the loader is part of libc6.
    libc.so.6 | libm.so.6 | libdl.so.2 | libpthread.so.0 | librt.so.1 | ld-linux-x86-64.so.2) ;;
    libgcc_s.so.1) deps="$deps, libgcc-s1" ;;
    # xcap's Linux screen capture pulls these in on the agent.
    libgbm.so.1) deps="$deps, libgbm1" ;;
    libwayland-client.so.0) deps="$deps, libwayland-client0" ;;
    libxcb.so.1) deps="$deps, libxcb1" ;;
    *) die "'$lib' has no Debian dependency mapped in packaging/deb/build-deb.sh" ;;
    esac
done

if [ "$package" = agent ]; then
    # The agent spawns ffmpeg for VP9/Opus capture and muxing.
    deps="$deps, ffmpeg"
fi

build=$(mktemp -d)
# `mktemp` makes it 0700; 0755 is what a package root must be.
chmod 755 "$build"
trap 'rm -rf "$build"' EXIT
trap 'exit 1' INT TERM

# Copy the staged tree verbatim so its directory and file modes survive into the
# archive; `dpkg-deb --root-owner-group` normalises ownership to root:root.
cp -a "$stage/." "$build/"

# /usr/share/doc/<pkg>/copyright. The workspace is GPL-3.0-or-later; the server
# additionally embeds the vendored arcly-stream fork, which is MIT.
install -d -m755 "$build/usr/share/doc/$name"
{
    cat <<EOF
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: screen-spy
Source: https://github.com/michalslonina/screen_spy

Files: *
Copyright: 2026 Michal Slonina
License: GPL-3.0-or-later
EOF
    if [ "$package" = server ]; then
        cat <<'EOF'
Comment: The server binary statically links the vendored arcly-stream 0.8.3 fork
 (MIT), with local changes for RTSP audio egress and RTMPS/RTSPS; see
 vendor/arcly-stream/FORK.md and vendor/arcly-stream/LICENSE in the source tree.

License: GPL-3.0-or-later
 On Debian systems the full text of the GNU General Public License version 3 can be found in
 /usr/share/common-licenses/GPL-3.

License: MIT
 Permission is hereby granted, free of charge, to any person obtaining a copy
 of this software and associated documentation files (the "Software"), to deal
 in the Software without restriction, including without limitation the rights
 to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
 copies of the Software, and to permit persons to whom the Software is
 furnished to do so, subject to the following conditions:
 .
 The above copyright notice and this permission notice shall be included in all
 copies or substantial portions of the Software.
 .
 THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
 IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
 FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
 AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
 LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
 OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
 SOFTWARE.
EOF
    else
        cat <<'EOF'

License: GPL-3.0-or-later
 On Debian systems the full text of the GNU General Public License version 3 can be found in
 /usr/share/common-licenses/GPL-3.
EOF
    fi
} >"$build/usr/share/doc/$name/copyright"
chmod 644 "$build/usr/share/doc/$name/copyright"

size=$(du -sk --apparent-size "$build" | cut -f1)

install -d "$build/DEBIAN"
chmod 755 "$build/DEBIAN"
cat >"$build/DEBIAN/control" <<EOF
Package: $name
Version: $version
Architecture: $arch
Maintainer: Michal Slonina <michal.slonina@gmail.com>
Installed-Size: $size
Depends: $deps
Section: $section
Priority: optional
Homepage: https://github.com/michalslonina/screen_spy
Description: $synopsis
$body
EOF
chmod 644 "$build/DEBIAN/control"

# The config is a conffile so an upgrade never clobbers an edited server.toml.
if [ "$package" = server ]; then
    printf '/etc/screen-spy/server.toml\n' >"$build/DEBIAN/conffiles"
    chmod 644 "$build/DEBIAN/conffiles"
fi

# Maintainer scripts. postinst creates the daemon user (best-effort) and prints
# how to enable the service rather than enabling it; prerm/postrm stop and
# disable cleanly and never touch /var/lib/screen-spy or the conffile.
if [ "$package" = server ]; then
    cat >"$build/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e

# Create the screen-spy user if systemd-sysusers is available; do not fail on
# systems without it (the packaged sysusers.d fragment takes effect at next
# provision).
if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers /usr/lib/sysusers.d/screen-spy.conf
fi

# The packaged /var/lib/screen-spy is root-owned; hand it to the daemon user so
# the HLS media plane can write. Idempotent across upgrades.
if getent passwd screen-spy >/dev/null 2>&1; then
    chown -R screen-spy:screen-spy /var/lib/screen-spy
fi

if [ "$1" = configure ]; then
    echo "screen-spy-server is not enabled by default."
    echo "Enable it with: sudo systemctl enable --now screen-spy-server"
fi

exit 0
EOF
    cat >"$build/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e

# Stop the daemon on remove/upgrade; drop the enablement only on remove. Data
# (/var/lib/screen-spy) and the conffile survive even a purge: dpkg deletes
# conffiles and empty directories on purge, so stash the conffile inside the
# data directory here (which also keeps that directory non-empty, so dpkg does
# not remove it) and restore it in postrm.
if [ "$1" = remove ]; then
    mkdir -p /var/lib/screen-spy
    if [ -f /etc/screen-spy/server.toml ]; then
        cp -p /etc/screen-spy/server.toml /var/lib/screen-spy/.server.toml.dpkg-preserve
    fi
fi

if command -v systemctl >/dev/null 2>&1; then
    case "$1" in
    remove)
        systemctl stop screen-spy-server >/dev/null 2>&1 || true
        systemctl disable screen-spy-server >/dev/null 2>&1 || true
        ;;
    upgrade | deconfigure | failed-upgrade)
        systemctl stop screen-spy-server >/dev/null 2>&1 || true
        ;;
    esac
fi

exit 0
EOF
    cat >"$build/DEBIAN/postrm" <<'EOF'
#!/bin/sh
set -e

# Only purge needs work. dpkg deletes the conffile and empties /etc/screen-spy
# *before* this runs, so restore the conffile from the stash prerm left in the
# data directory and keep the data directory. The zero-byte .keep stops dpkg's
# post-purge rmdir from removing the data directory (it only removes empty
# directories). The stash is deliberately left untouched on a plain remove:
# `apt-get purge` first runs a plain remove (postrm `remove`) and only then
# purges, so dropping the stash there would break the restore below.
case "$1" in
purge)
    install -d -m750 /var/lib/screen-spy
    : > /var/lib/screen-spy/.keep
    if [ -f /var/lib/screen-spy/.server.toml.dpkg-preserve ]; then
        install -d -m750 /etc/screen-spy
        cp -p /var/lib/screen-spy/.server.toml.dpkg-preserve /etc/screen-spy/server.toml
        chmod 640 /etc/screen-spy/server.toml
        rm -f /var/lib/screen-spy/.server.toml.dpkg-preserve
    fi
    if getent passwd screen-spy >/dev/null 2>&1; then
        chown -R screen-spy:screen-spy /var/lib/screen-spy
    fi
    if command -v systemctl >/dev/null 2>&1; then
        systemctl disable screen-spy-server >/dev/null 2>&1 || true
    fi
    ;;
esac

exit 0
EOF
    chmod 755 "$build/DEBIAN/postinst" "$build/DEBIAN/prerm" "$build/DEBIAN/postrm"
fi

# The agent ships a systemd *user* unit; do not enable it, just say how.
if [ "$package" = agent ]; then
    cat >"$build/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e

if [ "$1" = configure ]; then
    echo "screen-spy-agent is a per-user service and is not enabled by default."
    echo "Enable it for your user with: systemctl --user enable --now screen-spy-agent"
fi

exit 0
EOF
    chmod 755 "$build/DEBIAN/postinst"
fi

mkdir -p "$out"
deb=$out/${name}_${version}_${arch}.deb
dpkg-deb --root-owner-group -Zxz --build "$build" "$deb" >/dev/null

echo "$deb"
