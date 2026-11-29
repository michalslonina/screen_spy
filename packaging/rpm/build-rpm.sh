#!/usr/bin/env bash
# Build one screen-spy .rpm from a staged tree.
#
#     packaging/rpm/build-rpm.sh --package <server|cli|agent> \
#         --version <v> --stage packaging/stage/<pkg> --out <dir>
#
# One invocation per package. The tree is copied verbatim (its 0640/0750/0755
# modes are part of the contract) and `rpmbuild` builds the package from
# packaging/rpm/screen-spy.spec. The tree comes from scripts/package-build.sh;
# nothing here runs cargo.
#
# `Requires` is *measured*, not guessed: every NEEDED shared library the binary
# references must be in the map below — a new one is a build failure, not an
# install that silently misses it. screen-spy-agent additionally requires
# ffmpeg (it shells out for capture/encoding).
#
# RPM has no `~` in a version, so the CI version is split into a Version/Release
# pair before rpmbuild:
#   0.1.0~gitd6cd4a3  ->  Version 0.1.0, Release 0.gitd6cd4a3
#   1.2.3             ->  Version 1.2.3,  Release 1
#   0.0.1-prelease    ->  Version 0.0.1,  Release 0.prelease
# Release 0.<n> sorts below Release 1, so an untagged or pre-release build stays
# below the release. A SemVer pre-release's hyphen becomes a dot in the RPM
# Release because RPM forbids `-` there.
#
# rpmbuild is used wherever it is found: with rpm-build on the host the build
# runs directly; on the Ubuntu CI runner (no rpmbuild) it runs inside a Fedora
# container. The rpmbuild command is written once to a build script in the work
# directory and executed identically in both cases.
set -euo pipefail
umask 022

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
root=$(CDPATH= cd -- "$here/../.." && pwd)

package=
version=
stage=
out=$root/dist-rpm

usage() {
    cat <<'EOF'
usage: build-rpm.sh --package <server|cli|agent> --version <v>
                    --stage packaging/stage/<pkg> --out <dir>
EOF
}

die() {
    echo "build-rpm: $*" >&2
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

# Split the CI version into an RPM Version/Release pair. RPM has no `~`, so the
# pre-release separator becomes the `0.` release prefix (sorts below a release).
case $version in
*~*)
    rpm_version=${version%%~*}
    rpm_release="0.${version#*~}"
    ;;
*-*)
    # SemVer pre-release tag (v0.0.1-prelease): keep the numeric Version and
    # put the pre-release after the `0.` release prefix, with RPM-safe dots.
    rpm_version=${version%%-*}
    prerelease=${version#*-}
    rpm_release="0.${prerelease//-/.}"
    ;;
*)
    rpm_version=$version
    rpm_release=1
    ;;
esac
# RPM version/release characters: letters, digits, dots and underscores only.
for v in "$rpm_version" "$rpm_release"; do
    case $v in
    '' | *[!0-9A-Za-z._]*) die "invalid RPM version/release derived from '$version'" ;;
    esac
done

[ -d "$stage" ] || die "no stage directory at '$stage'"
binpath=$stage/usr/bin/$bin
[ -x "$binpath" ] || die "no executable at '$binpath'"
command -v readelf >/dev/null 2>&1 || die "readelf (binutils) is required to measure NEEDED"
readelf -h "$binpath" >/dev/null 2>&1 || die "$binpath is not an ELF binary"

# The measured Requires. Every NEEDED library must map to a Fedora package; an
# unknown one fails the build (the `*)` arm). The glibc family is one package;
# the loader is part of glibc. No per-symbol glibc floor is added here:
# rpmbuild's auto-requires records the versioned libc symbols itself.
needed=$(readelf -d "$binpath" | sed -n 's/.*(NEEDED).*\[\(.*\)\]/\1/p' | sort -u)
[ -n "$needed" ] || die "no NEEDED entries read from $binpath"

deps=""
for lib in $needed; do
    case $lib in
    # The C library family is one package; the loader is part of glibc.
    ld-linux-x86-64.so.2 | libc.so.6 | libm.so.6 | libdl.so.2 | libpthread.so.0 | librt.so.1 | libresolv.so.2 | libutil.so.1)
        dep=glibc ;;
    libgcc_s.so.1) dep=libgcc ;;
    libstdc++.so.6) dep=libstdc++ ;;
    libcrypt.so.1) dep=libxcrypt ;;
    # xcap's Linux screen capture pulls these in on the agent.
    libgbm.so.1) dep=mesa-libgbm ;;
    libwayland-client.so.0) dep=libwayland-client ;;
    libxcb.so.1) dep=libxcb ;;
    *) die "unmapped NEEDED '$lib' in $binpath: add a Fedora package mapping to packaging/rpm/build-rpm.sh" ;;
    esac
    deps="$deps $dep"
done

if [ "$package" = agent ]; then
    # The agent spawns ffmpeg for VP9/Opus capture and muxing. Hard, not
    # Recommends, matching the .deb Depends. On Fedora this is RPM Fusion's
    # `ffmpeg` (stock Fedora only ships `ffmpeg-free`).
    deps="$deps ffmpeg"
fi
requires=$(printf '%s\n' $deps | sort -u | tr '\n' ' ' | sed 's/^ //; s/ $//')
[ -n "$requires" ] || die "empty Requires"

# Absolutise the output dir; the container path bind-mounts it at its absolute
# path and a relative --out would not survive into the container.
case $out in
/*) ;;
*) out=$(pwd)/$out ;;
esac

work=$(mktemp -d)
# `mktemp` makes it 0700; keep it traversable so the host can copy the .rpm out
# after a container run wrote it as root.
chmod 755 "$work"
runtime=
image=
rpm_container=0
cleanup() {
    if [ "$rpm_container" = 1 ] && [ -n "$runtime" ]; then
        # A container run leaves root-owned files in the bind mount; clear them
        # from inside a container before the host-side rm.
        "$runtime" run --rm -v "$work:$work" "$image" sh -c 'rm -rf "$1"' sh "$work" >/dev/null 2>&1 || true
    fi
    rm -rf "$work" >/dev/null 2>&1 || true
}
trap cleanup EXIT
trap 'exit 1' INT TERM

# Assemble the rpmbuild work tree: the staged tree as Source0, the license
# texts, the spec, and one build script that runs rpmbuild with the same
# arguments whether it executes on the host or inside the container.
mkdir -p "$work"/SOURCES "$work"/SPECS "$work"/BUILD "$work"/RPMS "$work"/SRPMS "$work"/tmp
mkdir -p "$work/SOURCES/$name-$rpm_version"
cp -a "$stage/." "$work/SOURCES/$name-$rpm_version/"
cp "$root/LICENSE" "$work/SOURCES/GPL-3.0-or-later.txt"
cp "$root/vendor/arcly-stream/LICENSE" "$work/SOURCES/MIT-arcly-stream.txt"
tar -C "$work/SOURCES" -czf "$work/SOURCES/$name-$rpm_version-fhs.tar.gz" "$name-$rpm_version"
cp "$here/screen-spy.spec" "$work/SPECS/"

cat >"$work/build.sh" <<EOF
#!/bin/sh
set -eu
rpmbuild -bb \\
  --define "_topdir $work" \\
  --define "_tmppath $work/tmp" \\
  --define "ss_pkg $package" \\
  --define "ss_version $rpm_version" \\
  --define "ss_release $rpm_release" \\
  --define "ss_requires $requires" \\
  "$work/SPECS/screen-spy.spec"
EOF
chmod 755 "$work/build.sh"

if command -v rpmbuild >/dev/null 2>&1; then
    "$work/build.sh"
else
    runtime=$(command -v docker || command -v podman || true)
    [ -n "$runtime" ] || die "no rpmbuild on PATH and no docker/podman to run one"
    image=${RPM_BUILD_IMAGE:-fedora:41}
    rpm_container=1
    "$runtime" run --rm -v "$work:$work" "$image" sh -c '
        set -eu
        dnf -y -q install rpm-build >/dev/null
        exec "$1"
    ' sh "$work/build.sh"
fi

rpm=$(find "$work/RPMS/x86_64" -name '*.rpm' -print -quit 2>/dev/null || true)
[ -n "$rpm" ] || die "rpmbuild produced no .rpm in $work/RPMS/x86_64"

mkdir -p "$out"
cp "$rpm" "$out/"
echo "$out/$(basename "$rpm")"
