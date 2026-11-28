#!/usr/bin/env bash
# Build one screen-spy portable tarball from a staged tree.
#
#     packaging/portable/build-portable.sh --package <server|cli|agent> \
#         --version <v> --stage packaging/stage/<pkg> --out <dir>
#
# One invocation per package. The tree is copied verbatim under a top-level
# <name>-<ver>/ directory, the license texts and an INSTALL are added, and GNU
# tar builds <name>-<ver>-x86_64.tar.gz with root:root ownership (the
# 0640/0750/0755 modes are part of the contract). The tree comes from
# scripts/package-build.sh; nothing here runs cargo.
#
# The CI version is translated into a tarball-filename-safe spelling before it
# reaches the filename or the top-level directory:
#   0.1.0~gitd6cd4a3  ->  0.1.0-gitd6cd4a3  (untagged build)
#   1.2.3             ->  1.2.3             (tagged release)
# Debian's `~` is a pre-release separator that sorts *below* the release. It is
# not filename-safe for a portable artifact (shell tilde expansion at word
# start, and HTTP/CDN asset URLs mangle it), so it maps to `-`, the SemVer
# pre-release separator, which also sorts below the release. The tag-vs-untagged
# ordering is therefore preserved and stays explicit: a name with `-git<sha>` is
# an untagged build and sorts below the tagged `X.Y.Z`.
#
# The runtime requirements are *measured*, not guessed: every NEEDED shared
# library the binary references must be in the map below — a new one is a build
# failure, not an INSTALL that silently omits a requirement — and the glibc
# floor is the highest GLIBC_x.y symbol version the binary references. Both are
# written into the INSTALL file. screen-spy-agent additionally requires ffmpeg
# (it shells out for capture/encoding).
set -euo pipefail
umask 022

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)

package=
version=
stage=
out=$root/dist-portable

usage() {
    cat <<'EOF'
usage: build-portable.sh --package <server|cli|agent> --version <v>
                         --stage packaging/stage/<pkg> --out <dir>
EOF
}

die() {
    echo "build-portable: $*" >&2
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
    ;;
cli)
    name=screen-spy
    bin=screen-spy
    ;;
agent)
    name=screen-spy-agent
    bin=screen-spy-agent
    ;;
'') die "--package <server|cli|agent> is required" ;;
*) die "unknown package '$package' (want server|cli|agent)" ;;
esac

[ -n "$version" ] || die "--version is required"

# Translate the CI version into a tarball-filename-safe spelling. Debian's `~`
# (pre-release, sorts below the release) maps to `-` (the SemVer pre-release
# separator, also sorting below the release). Only the separator changes; the
# `git<sha>` suffix is left intact so an untagged build stays recognisable.
tarball_version=${version//\~/-}
# A portable filename lives in filesystems, shells and asset URLs, so allow only
# letters, digits, dots, hyphens, plus and underscore.
case $tarball_version in
'' | *[!0-9A-Za-z.+_-]*) die "invalid tarball version '$tarball_version' derived from '$version'" ;;
esac

[ -d "$stage" ] || die "no stage directory at '$stage'"
binpath=$stage/usr/bin/$bin
[ -x "$binpath" ] || die "no executable at '$binpath'"
command -v objdump >/dev/null 2>&1 || die "objdump (binutils) is required to measure the glibc floor"
command -v readelf >/dev/null 2>&1 || die "readelf (binutils) is required to measure NEEDED"
readelf -h "$binpath" >/dev/null 2>&1 || die "$binpath is not an ELF binary"

# The highest glibc symbol version the binary references. A binary cannot run on
# a glibc older than the one it linked against, so this *is* the floor, and it
# is written into INSTALL so the reader knows what they must provide.
glibc=$(objdump -T "$binpath" | grep -o 'GLIBC_[0-9]\+\.[0-9]\+' | cut -d_ -f2 | sort -Vu | tail -1)
[ -n "$glibc" ] || die "could not measure the glibc symbol floor from $binpath"

# The measured runtime requirements (distro-neutral names, written to INSTALL).
# Every NEEDED library must be in the map below; an unknown one fails the build.
extra=
needed=$(readelf -d "$binpath" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | sort -u)
[ -n "$needed" ] || die "no NEEDED entries read from $binpath"
for lib in $needed; do
    case $lib in
    # The C library family is one requirement; the loader is part of glibc.
    ld-linux-x86-64.so.2 | libc.so.6 | libm.so.6 | libdl.so.2 | libpthread.so.0 | librt.so.1 | libresolv.so.2 | libutil.so.1)
        continue ;;
    libgcc_s.so.1) req=libgcc_s ;;
    libstdc++.so.6) req=libstdc++ ;;
    # xcap's Linux screen capture pulls these in on the agent.
    libgbm.so.1) req=libgbm ;;
    libwayland-client.so.0) req=libwayland-client ;;
    libxcb.so.1) req=libxcb ;;
    *) die "unmapped NEEDED '$lib' in $binpath: add a portable requirement mapping to packaging/portable/build-portable.sh" ;;
    esac
    extra="$extra $req"
done

if [ "$package" = agent ]; then
    # The agent spawns ffmpeg for VP9/Opus capture and muxing.
    extra="$extra ffmpeg"
fi

extra=$(printf '%s\n' $extra | sort -u | sed '/^$/d')
req_block="  glibc >= $glibc"
for req in $extra; do
    req_block="$req_block
  $req"
done

work=$(mktemp -d)
# `mktemp` makes it 0700; 0755 is what a package root must be.
chmod 755 "$work"
trap 'rm -rf "$work"' EXIT
trap 'exit 1' INT TERM

top=$work/$name-$tarball_version
mkdir -p "$top"

# Copy the staged tree verbatim so its directory and file modes survive into the
# archive; the tar step below normalises ownership to root:root.
cp -a "$stage/." "$top/"

# /usr/share/licenses/<pkg>/. The workspace is GPL-3.0-or-later; the server
# additionally embeds the vendored arcly-stream fork, which is MIT.
install -d -m755 "$top/usr/share/licenses/$name"
install -m644 "$root/LICENSE" "$top/usr/share/licenses/$name/GPL-3.0-or-later.txt"
if [ "$package" = server ]; then
    install -m644 "$root/vendor/arcly-stream/LICENSE" "$top/usr/share/licenses/$name/MIT-arcly-stream.txt"
fi

# A short INSTALL at the top level: the exact user/config/unit steps. No secrets
# are written here — the example token stays the literal placeholder the config
# already carries.
case $package in
server)
    cat >"$top/INSTALL" <<EOF
screen-spy-server $tarball_version — portable tarball

Layout (installed under /)
  usr/bin/screen-spy-server                     executable
  usr/lib/systemd/system/screen-spy-server.service
  usr/lib/sysusers.d/screen-spy.conf            systemd-sysusers fragment
  usr/share/licenses/screen-spy-server/         GPL-3.0-or-later + MIT (arcly-stream)
  etc/screen-spy/server.toml                    0640, directory 0750
  var/lib/screen-spy/                           0750

Runtime requirements (measured from the binary)
$req_block

Install (from this directory, as root)
  1. Copy the tree into place:
       sudo cp -a usr/. /usr/
       sudo cp -a etc/. /etc/
       sudo cp -a var/. /var/
  2. Create the daemon user:
       sudo systemd-sysusers usr/lib/sysusers.d/screen-spy.conf
     (without systemd-sysusers:)
       sudo useradd -r -d /var/lib/screen-spy -s /usr/sbin/nologin screen-spy
  3. Put the shared token in /etc/screen-spy/server.toml. It ships with the
     literal placeholder REPLACE-WITH-THE-SHARED-TOKEN; keep the file 0640 and
     its directory 0750.
  4. Hand the data directory to the daemon user:
       sudo chown -R screen-spy:screen-spy /var/lib/screen-spy
  5. Enable and start the service:
       sudo systemctl daemon-reload
       sudo systemctl enable --now screen-spy-server
EOF
    ;;
cli)
    cat >"$top/INSTALL" <<EOF
screen-spy $tarball_version — portable tarball

Layout (installed under /)
  usr/bin/screen-spy
  usr/share/licenses/screen-spy/GPL-3.0-or-later.txt

Runtime requirements (measured from the binary)
$req_block

Install
  1. Copy the binary into place (as root):
       sudo cp -a usr/. /usr/
  2. Point it at a server and token:
       screen-spy init --server http://SERVER:8787 --token TOKEN
       screen-spy health
EOF
    ;;
agent)
    cat >"$top/INSTALL" <<EOF
screen-spy-agent $tarball_version — portable tarball

Layout (installed under /)
  usr/bin/screen-spy-agent
  usr/lib/systemd/user/screen-spy-agent.service   per-user unit
  usr/share/licenses/screen-spy-agent/GPL-3.0-or-later.txt

Runtime requirements (measured from the binary)
$req_block

Install
  1. Copy the files into place (as root):
       sudo cp -a usr/. /usr/
  2. Write the per-user config and put the shared token in it:
       screen-spy-agent --init-config
       # set server_url = "ws://SERVER:8787/agent" and token = "..."
       # in ~/.config/screen-spy/agent.toml
  3. Enable and start the per-user service:
       systemctl --user daemon-reload
       systemctl --user enable --now screen-spy-agent
EOF
    ;;
esac
chmod 644 "$top/INSTALL"

mkdir -p "$out"
tarball=$out/$name-$tarball_version-x86_64.tar.gz
# GNU tar, normalised to root:root so the archive is owned identically whether
# the caller runs as the CI runner or a developer.
tar -C "$work" --owner=0 --group=0 --numeric-owner -czf "$tarball" "$name-$tarball_version"

echo "$tarball"
