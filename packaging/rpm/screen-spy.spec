# Binary repackage of the prebuilt screen-spy tree (Ubuntu 24.04 / glibc 2.39).
# No %build from source: Source0 is the FHS staging tree assembled by
# build-rpm.sh, which also measures the ELF NEEDED entries and passes the
# resulting Fedora package list in ss_requires. One spec, three packages;
# build-rpm.sh runs rpmbuild once per package with --define "ss_pkg <pkg>".
#
# RPM has no `~` in a version, so build-rpm.sh splits the CI version into a
# Version/Release pair before calling rpmbuild:
#   0.1.0~gitd6cd4a3  ->  Version 0.1.0, Release 0.gitd6cd4a3
#   1.2.3             ->  Version 1.2.3,  Release 1
# Release 0.<n> sorts below Release 1, so the untagged build stays below the tag.
#
# There is no explicit per-symbol glibc floor in Requires below: rpmbuild's
# automatic dependency generator records the versioned libc symbols the binary
# references (e.g. libc.so.6(GLIBC_2.39)(64bit)), which *is* the floor, and the
# build host (Fedora 41+/EL10, glibc >= 2.39) is what makes that resolvable.
# No package names are guessed; the explicit Requires come from the measured map.
%global debug_package %{nil}

%{!?ss_pkg:%global ss_pkg server}
%{!?ss_version:%global ss_version 0.1.0}
%{!?ss_release:%global ss_release 1}
%{!?ss_requires:%global ss_requires glibc}

%if "%{ss_pkg}" == "server"
%global pkgname screen-spy-server
%global pkgsummary screen-spy control server
%endif
%if "%{ss_pkg}" == "cli"
%global pkgname screen-spy
%global pkgsummary screen-spy command-line client
%endif
%if "%{ss_pkg}" == "agent"
%global pkgname screen-spy-agent
%global pkgsummary screen-spy capture agent
%endif

Name:           %{pkgname}
Version:        %{ss_version}
Release:        %{ss_release}
Summary:        %{pkgsummary}
# No dist tag: one RPM, identical filename on every target, because every
# library requirement is a soname-style auto-require or a measured package name.
License:        GPL-3.0-or-later
URL:            https://github.com/michalslonina/screen_spy
Source0:        %{name}-%{version}-fhs.tar.gz
Source1:        GPL-3.0-or-later.txt
Source2:        MIT-arcly-stream.txt
ExclusiveArch:  x86_64
Requires:       %{ss_requires}

%description
%if "%{ss_pkg}" == "server"
Self-hosted control server for screen-spy: brokers capture agents and viewer
clients, serves the browser live view, REST API and WebSocket, and an optional
RTSP/RTMP/HLS media plane.
%endif
%if "%{ss_pkg}" == "cli"
Command-line client for a screen-spy server: pair agents, view live streams,
and drive capture controls from the terminal.
%endif
%if "%{ss_pkg}" == "agent"
Capture agent for screen-spy: captures the screen and audio and streams them to
a screen-spy control server, archiving long-GOP WebM segments and publishing a
live view. Requires ffmpeg for encoding.
%endif

%prep
%setup -q

%install
rm -rf %{buildroot}
install -d %{buildroot}

# The staged tree (usr/, and for the server also etc/ and var/) is copied
# verbatim so its 0755/0644/0640/0750 modes survive into the payload.
cp -a usr %{buildroot}/
%if "%{ss_pkg}" == "server"
cp -a etc %{buildroot}/
cp -a var %{buildroot}/
%endif

# RPM has no common-licenses directory; ship the license texts ourselves.
install -d -m755 %{buildroot}/usr/share/licenses/%{name}
install -m644 %{SOURCE1} %{buildroot}/usr/share/licenses/%{name}/GPL-3.0-or-later.txt
%if "%{ss_pkg}" == "server"
# The server statically links the vendored arcly-stream fork, which is MIT.
install -m644 %{SOURCE2} %{buildroot}/usr/share/licenses/%{name}/MIT-arcly-stream.txt
%endif

%if "%{ss_pkg}" == "server"
%pre
# No-op. The user is created in %post (mirroring the Debian postinst): on a
# fresh install the sysusers.d fragment is not on disk yet during %pre, and the
# /var/lib/screen-spy chown must happen after the payload is laid down.
exit 0

%post
# Create the screen-spy user if systemd-sysusers is available; do not fail on
# systems without it (the packaged sysusers.d fragment takes effect at next
# provision). rpm's native sysusers processing normally already did this.
if command -v systemd-sysusers >/dev/null 2>&1; then
    systemd-sysusers /usr/lib/sysusers.d/screen-spy.conf || :
fi

# /var/lib/screen-spy is owned by the daemon user so the HLS media plane can
# write. Idempotent across upgrades.
if getent passwd screen-spy >/dev/null 2>&1; then
    chown -R screen-spy:screen-spy /var/lib/screen-spy 2>/dev/null || :
fi

if [ "$1" -eq 1 ]; then
    echo "screen-spy-server is not enabled by default."
    echo "Enable it with: systemctl enable --now screen-spy-server"
fi
exit 0

%preun
# Stop the daemon on remove/upgrade; drop the enablement only on remove. Data
# (/var/lib/screen-spy) and the config are deliberately left alone here.
if command -v systemctl >/dev/null 2>&1; then
    if [ "$1" -eq 0 ]; then
        systemctl --no-reload disable --now screen-spy-server >/dev/null 2>&1 || :
    elif [ "$1" -eq 1 ]; then
        systemctl stop screen-spy-server >/dev/null 2>&1 || :
    fi
fi
exit 0

%postun
# After erase, drop the removed unit from systemd's view, and recreate the
# (now empty) data dir that rpm removed along with the package: the daemon's
# data directory is never deleted by these scripts, so it must survive an
# uninstall. A non-empty dir is never removed by rpm in the first place.
if [ "$1" -eq 0 ]; then
    if [ ! -d /var/lib/screen-spy ]; then
        install -d -m750 /var/lib/screen-spy
        if getent passwd screen-spy >/dev/null 2>&1; then
            chown -R screen-spy:screen-spy /var/lib/screen-spy 2>/dev/null || :
        fi
    fi
    if command -v systemctl >/dev/null 2>&1; then
        systemctl daemon-reload >/dev/null 2>&1 || :
    fi
fi
exit 0
%endif

%if "%{ss_pkg}" == "agent"
%post
# The agent ships a systemd *user* unit; do not enable it, just say how.
if [ "$1" -eq 1 ]; then
    echo "screen-spy-agent is a per-user service and is not enabled by default."
    echo "Enable it for your user with: systemctl --user enable --now screen-spy-agent"
fi
exit 0
%endif

%files
%if "%{ss_pkg}" == "server"
/usr/bin/screen-spy-server
/usr/lib/systemd/system/screen-spy-server.service
/usr/lib/sysusers.d/screen-spy.conf
%config(noreplace) %attr(0640,root,root) /etc/screen-spy/server.toml
%dir %attr(0750,root,root) /etc/screen-spy
%dir %attr(0750,screen-spy,screen-spy) /var/lib/screen-spy
/usr/share/licenses/%{name}/GPL-3.0-or-later.txt
/usr/share/licenses/%{name}/MIT-arcly-stream.txt
%endif
%if "%{ss_pkg}" == "cli"
/usr/bin/screen-spy
/usr/share/licenses/%{name}/GPL-3.0-or-later.txt
%endif
%if "%{ss_pkg}" == "agent"
/usr/bin/screen-spy-agent
/usr/lib/systemd/user/screen-spy-agent.service
/usr/share/licenses/%{name}/GPL-3.0-or-later.txt
%endif

%changelog
* Sat Nov 28 2026 Michal Slonina <michal.slonina@gmail.com> - 0.1.0-1
- Initial binary repackage of the prebuilt screen-spy tree.
