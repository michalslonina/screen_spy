#!/usr/bin/env bash
# Verify one packaging format's artifacts inside a clean container.
#
#     packaging/verify-package.sh --format <deb|rpm|portable> \
#         --image <docker-image> --dist <artifact-dir>
#
# The CI `verify` job runs this once per matrix leg. Each leg downloads the
# three artifacts for its format into --dist, then this script runs a clean
# container, installs them, proves every binary starts, asserts the shipped
# modes/owners survive the package manager, and prints one summary line per
# package plus the measured glibc floor per binary. Any missing container,
# unstartable binary, or wrong path/mode is a non-zero exit; nothing here is
# best-effort.
set -euo pipefail

format=
image=
dist=

die() {
    echo "verify-package: $*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case $1 in
    --format) format=$2; shift 2 ;;
    --image) image=$2; shift 2 ;;
    --dist) dist=$2; shift 2 ;;
    -h | --help) sed -n '2,12p' "$0"; exit 0 ;;
    *) die "unknown argument '$1'" ;;
    esac
done

case $format in
deb | rpm | portable) ;;
*) die "--format <deb|rpm|portable> is required" ;;
esac
[ -n "$image" ] || die "--image is required"
[ -d "$dist" ] || die "--dist '$dist' is not a directory"

command -v docker >/dev/null 2>&1 || die "docker is not available on this runner"

# The three artifacts for the format must already be downloaded. Fail before
# spending a container run on an empty or partial download.
n=$(find "$dist" -type f | wc -l)
[ "$n" -ge 3 ] || die "expected >=3 artifacts in '$dist', found $n"

run_container() {
    docker run --rm -i \
        -e VERIFY_FORMAT="$format" \
        -e VERIFY_IMAGE="$image" \
        -v "$dist:/pkg:ro" \
        "$image" sh -s
}

# A common helper body is duplicated below rather than shared, so each format's
# assertions are one readable block and a failure names the exact check.

case $format in
deb)
    run_container <<'EOF'
set -eu
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
# systemd provides systemd-sysusers, which the server postinst uses to create
# the daemon user; binutils provides objdump for the glibc floor lines.
apt-get install -y -qq systemd binutils >/dev/null
apt-get install -y -qq /pkg/*.deb >/dev/null

for p in screen-spy-server screen-spy screen-spy-agent; do
    v=$($p --version 2>&1) || { echo "FAIL: $p --version: $v" >&2; exit 1; }
    echo "ok: deb/$VERIFY_IMAGE $p -> $v"
done

getent passwd screen-spy >/dev/null || { echo "FAIL: screen-spy user missing after install" >&2; exit 1; }

for f in /usr/lib/systemd/system/screen-spy-server.service \
         /usr/lib/sysusers.d/screen-spy.conf \
         /etc/screen-spy/server.toml; do
    dpkg -L screen-spy-server | grep -Fxq "$f" || { echo "FAIL: $f not in dpkg -L" >&2; exit 1; }
done

[ "$(stat -c %a /etc/screen-spy)" = 750 ] || { echo "FAIL: /etc/screen-spy mode $(stat -c %a /etc/screen-spy), want 750" >&2; exit 1; }
[ "$(stat -c %a /etc/screen-spy/server.toml)" = 640 ] || { echo "FAIL: server.toml mode $(stat -c %a /etc/screen-spy/server.toml), want 640" >&2; exit 1; }
[ "$(stat -c %U:%G /var/lib/screen-spy)" = "screen-spy:screen-spy" ] || { echo "FAIL: /var/lib/screen-spy owner $(stat -c %U:%G /var/lib/screen-spy), want screen-spy:screen-spy" >&2; exit 1; }
[ "$(stat -c %a /var/lib/screen-spy)" = 750 ] || { echo "FAIL: /var/lib/screen-spy mode $(stat -c %a /var/lib/screen-spy), want 750" >&2; exit 1; }

for b in screen-spy-server screen-spy screen-spy-agent; do
    echo "glibc-floor $b: $(objdump -T /usr/bin/$b | grep -o 'GLIBC_[0-9]\+\.[0-9]\+' | cut -d_ -f2 | sort -Vu | tail -1)"
done

# Pin the data-safety guarantee. dpkg keeps conffiles on a plain remove and
# never removes a non-empty directory, so seed a real data file first: it must
# survive both a remove and a purge, while the conffile must survive a remove
# and be deleted by a purge (purge removing conffiles is correct behaviour).
mkdir -p /var/lib/screen-spy/hls
echo "verify segment" > /var/lib/screen-spy/hls/seg00001.ts

apt-get remove -y -qq screen-spy-server >/dev/null
[ -f /etc/screen-spy/server.toml ] || { echo "FAIL: plain remove deleted the conffile" >&2; exit 1; }
[ -f /var/lib/screen-spy/hls/seg00001.ts ] || { echo "FAIL: plain remove deleted data under /var/lib/screen-spy" >&2; exit 1; }
[ -d /var/lib/screen-spy ] || { echo "FAIL: plain remove deleted /var/lib/screen-spy" >&2; exit 1; }
echo "ok: deb/$VERIFY_IMAGE plain remove keeps conffile and data"

apt-get install -y -qq /pkg/screen-spy-server_*.deb >/dev/null

apt-get purge -y -qq screen-spy-server >/dev/null
[ -f /etc/screen-spy/server.toml ] && { echo "FAIL: purge kept the conffile (purge must remove it)" >&2; exit 1; }
[ -f /var/lib/screen-spy/hls/seg00001.ts ] || { echo "FAIL: purge deleted data under /var/lib/screen-spy" >&2; exit 1; }
[ -d /var/lib/screen-spy ] || { echo "FAIL: purge deleted /var/lib/screen-spy" >&2; exit 1; }
echo "ok: deb/$VERIFY_IMAGE purge keeps data and removes the conffile"
EOF
    ;;

rpm)
    run_container <<'EOF'
set -eu
# screen-spy-agent requires ffmpeg, which Fedora ships only via RPM Fusion.
dnf install -y -q https://download1.rpmfusion.org/free/fedora/rpmfusion-free-release-41.noarch.rpm >/dev/null
# The minimal image lacks systemd-sysusers; install systemd so the server's
# %post creates the daemon user. binutils provides objdump for the floor lines.
dnf install -y -q systemd binutils >/dev/null
dnf install -y -q /pkg/*.rpm >/dev/null

for p in screen-spy-server screen-spy screen-spy-agent; do
    v=$($p --version 2>&1) || { echo "FAIL: $p --version: $v" >&2; exit 1; }
    echo "ok: rpm/$VERIFY_IMAGE $p -> $v"
done

getent passwd screen-spy >/dev/null || { echo "FAIL: screen-spy user missing after install" >&2; exit 1; }

out=$(rpm -V screen-spy-server screen-spy screen-spy-agent 2>&1) || { echo "FAIL: rpm -V non-zero: $out" >&2; exit 1; }
[ -z "$out" ] || { echo "FAIL: rpm -V not clean: $out" >&2; exit 1; }

server_rpm=$(ls /pkg/screen-spy-server-*.rpm)
check_mode() {
    path=$1; want_mode=$2; want_owner=$3
    # rpm -qp --dump columns: path size mtime digest mode owner group ...
    line=$(rpm -qp --dump "$server_rpm" | awk -v p="$path" '$1 == p')
    [ -n "$line" ] || { echo "FAIL: $path not in rpm -qlp" >&2; exit 1; }
    mode=$(printf '%s\n' "$line" | awk '{print $5}')
    owner=$(printf '%s\n' "$line" | awk '{print $6}')
    group=$(printf '%s\n' "$line" | awk '{print $7}')
    perm=$(printf '%s' "$mode" | sed 's/.*\(...\)$/\1/')
    [ "$perm" = "$want_mode" ] || { echo "FAIL: $path mode $perm, want $want_mode" >&2; exit 1; }
    [ "$owner:$group" = "$want_owner" ] || { echo "FAIL: $path owner $owner:$group, want $want_owner" >&2; exit 1; }
}
check_mode /etc/screen-spy 750 root:root
check_mode /etc/screen-spy/server.toml 640 root:root
check_mode /var/lib/screen-spy 750 screen-spy:screen-spy
check_mode /usr/bin/screen-spy-server 755 root:root
check_mode /usr/lib/systemd/system/screen-spy-server.service 644 root:root
check_mode /usr/lib/sysusers.d/screen-spy.conf 644 root:root

for b in screen-spy-server screen-spy screen-spy-agent; do
    echo "glibc-floor $b: $(objdump -T /usr/bin/$b | grep -o 'GLIBC_[0-9]\+\.[0-9]\+' | cut -d_ -f2 | sort -Vu | tail -1)"
done

# Pin the data-safety guarantee: rpm never removes a non-empty directory, so
# seed a real data file and confirm it (and the directory) survive erase.
mkdir -p /var/lib/screen-spy/hls
echo "verify segment" > /var/lib/screen-spy/hls/seg00001.ts

dnf remove -y -q screen-spy-server >/dev/null
[ -f /var/lib/screen-spy/hls/seg00001.ts ] || { echo "FAIL: dnf remove deleted data under /var/lib/screen-spy" >&2; exit 1; }
[ -d /var/lib/screen-spy ] || { echo "FAIL: dnf remove deleted /var/lib/screen-spy" >&2; exit 1; }
echo "ok: rpm/$VERIFY_IMAGE dnf remove keeps /var/lib/screen-spy and its data"
EOF
    ;;

portable)
    run_container <<'EOF'
set -eu
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
# The tarballs carry no dependencies; install the agent's measured runtime libs
# plus binutils for the floor lines.
apt-get install -y -qq libgbm1 libwayland-client0 libxcb1 ffmpeg binutils >/dev/null
mkdir -p /tmp/portable
for t in /pkg/*.tar.gz; do tar -xzf "$t" -C /tmp/portable; done

[ "$(find /tmp/portable -maxdepth 1 -mindepth 1 -type d | wc -l)" -eq 3 ] || { echo "FAIL: expected 3 extracted tarballs" >&2; exit 1; }

server_bin=$(find /tmp/portable -type f -path '*/usr/bin/screen-spy-server' -executable)
cli_bin=$(find /tmp/portable -type f -path '*/usr/bin/screen-spy' -executable)
agent_bin=$(find /tmp/portable -type f -path '*/usr/bin/screen-spy-agent' -executable)
for b in "$server_bin" "$cli_bin" "$agent_bin"; do
    [ -n "$b" ] && [ -x "$b" ] || { echo "FAIL: missing executable in tarball" >&2; exit 1; }
    v=$($b --version 2>&1) || { echo "FAIL: $(basename "$b") --version: $v" >&2; exit 1; }
    echo "ok: portable/$VERIFY_IMAGE $(basename "$b") -> $v"
    echo "glibc-floor $(basename "$b"): $(objdump -T "$b" | grep -o 'GLIBC_[0-9]\+\.[0-9]\+' | cut -d_ -f2 | sort -Vu | tail -1)"
done

server_top=$(printf '%s\n' "$server_bin" | sed 's#/usr/bin/screen-spy-server$##')
agent_top=$(printf '%s\n' "$agent_bin" | sed 's#/usr/bin/screen-spy-agent$##')
[ "$(stat -c %a "$server_top/etc/screen-spy")" = 750 ] || { echo "FAIL: tarball /etc/screen-spy mode" >&2; exit 1; }
[ "$(stat -c %a "$server_top/etc/screen-spy/server.toml")" = 640 ] || { echo "FAIL: tarball server.toml mode" >&2; exit 1; }
[ "$(stat -c %a "$server_top/var/lib/screen-spy")" = 750 ] || { echo "FAIL: tarball /var/lib/screen-spy mode" >&2; exit 1; }
[ "$(stat -c %a "$server_bin")" = 755 ] || { echo "FAIL: tarball server binary mode" >&2; exit 1; }
[ "$(stat -c %a "$server_top/usr/lib/systemd/system/screen-spy-server.service")" = 644 ] || { echo "FAIL: tarball server unit mode" >&2; exit 1; }
[ "$(stat -c %a "$server_top/usr/lib/sysusers.d/screen-spy.conf")" = 644 ] || { echo "FAIL: tarball sysusers mode" >&2; exit 1; }
[ "$(stat -c %a "$cli_bin")" = 755 ] || { echo "FAIL: tarball cli binary mode" >&2; exit 1; }
[ "$(stat -c %a "$agent_bin")" = 755 ] || { echo "FAIL: tarball agent binary mode" >&2; exit 1; }
[ "$(stat -c %a "$agent_top/usr/lib/systemd/user/screen-spy-agent.service")" = 644 ] || { echo "FAIL: tarball agent unit mode" >&2; exit 1; }

# The only token in the shipped config is the literal placeholder; a real
# secret in the tarball is a failure.
token=$(sed -n 's/^[[:space:]]*token[[:space:]]*=[[:space:]]*"\([^"]*\)"/\1/p' "$server_top/etc/screen-spy/server.toml")
[ "$token" = "REPLACE-WITH-THE-SHARED-TOKEN" ] || { echo "FAIL: unexpected token in tarball config" >&2; exit 1; }
if find /tmp/portable \( -name '*.key' -o -name '*.pem' -o -name '*.crt' \) | grep -q .; then
    echo "FAIL: key/cert material in tarball" >&2
    exit 1
fi
echo "ok: portable/$VERIFY_IMAGE modes and placeholder token"
EOF
    ;;
esac
