# Packaging

One build, every format. The three binaries are compiled once — `--profile dist`
on the Ubuntu 24.04 image — into three staged trees, and every package below
repackages those trees. No format builds screen-spy from source, so the
executable inside a `.deb`, `.rpm` and tarball is the same bytes.

## The build

```sh
scripts/package-build.sh [VERSION]
```

Run from the repo root. On the host it builds `packaging/ubuntu-24.04.Dockerfile`
and re-enters it, so this is the same path the CI `build` job runs. It compiles
`--profile dist`, then stages three trees under `packaging/stage/`:

```
server/  usr/bin/screen-spy-server
         usr/lib/systemd/system/screen-spy-server.service
         etc/screen-spy/server.toml        (0640; dir 0750; placeholder token)
         usr/lib/sysusers.d/screen-spy.conf
         var/lib/screen-spy/               (0750)
cli/     usr/bin/screen-spy
agent/   usr/bin/screen-spy-agent
         usr/lib/systemd/user/screen-spy-agent.service
```

The script prints the version and each tree's `find -printf '%m %p\n'` listing,
exits non-zero on a missing binary, and refuses to run outside the repo root.
The three packages are server, cli, agent — one per tree. `scripts/install.sh`
is a separate per-user source install and is untouched.

## The floor: Ubuntu 24.04 / glibc 2.39

A binary only runs on a glibc at least as new as the one it linked against, and
the image is the compatibility statement: build on Ubuntu 24.04 (glibc 2.39) and
the packages run on Ubuntu 24.04+/Mint 22+/Debian 13+/Fedora 40+; Ubuntu 22.04
and Debian 12 (glibc 2.35–2.36) are not supported. The deb/rpm scripts should
measure the exact symbol floor rather than hardcode it, as LARG does.

## Formats

Per-format scripts are dropped in by later agents:

| format | script | artifacts |
|---|---|---|
| Debian/Ubuntu | `deb/build-deb.sh` | three `.deb` |
| RPM | `rpm/build-rpm.sh` | three `.rpm` |
| tarball | `portable/build-portable.sh` | three `.tar.gz` |
| Arch | `arch/PKGBUILD` | three `.pkg.tar.zst`, built from the release tarballs (not in CI) |

The contract each format script implements:

```sh
packaging/<format>/build-<format>.sh \
  --package <server|cli|agent> --version <v> \
  --stage packaging/stage/<package> --out <dir>
```

One invocation per package; the workflow matrixes over `server`, `cli`, `agent`.

The RPM build splits the version pair (`0.1.0~git<sha>` → `Version: 0.1.0`,
`Release: 0.git<sha>`), because RPM has no `~`. `screen-spy-agent` requires
`ffmpeg`, which on Fedora comes from RPM Fusion — stock Fedora only ships
`ffmpeg-free`, and that cannot encode the H.264 the live view uses.

The tarball build maps the same `~` to `-` for the filename and top-level
directory (`0.1.0~git<sha>` → `0.1.0-git<sha>`), so an untagged build is a
recognisable pre-release that still sorts below the tagged `X.Y.Z`. The Arch
PKGBUILD only ever sees a tagged `X.Y.Z`, because only tag pushes attach
tarballs to a GitHub Release.

## Version scheme

A tag `vX.Y.Z` names the release `X.Y.Z`; an untagged build is
`0.1.0~git<shortsha>`, which sorts below the release. The CI `build` job derives
the version the same way the script's fallback does.

## CI

`.github/workflows/package.yml` is the only supported build path. `build`
compiles and stages once, then `deb`/`rpm`/`portable` repackage the trees and
`verify` installs each artifact in a clean container; a tag push attaches the
artifacts to a GitHub Release, a `workflow_dispatch` run leaves them as workflow
artifacts.

`packaging/verify-package.sh` runs one leg per (format, image): install, run
each `--version`, assert the shipped modes/owners and that plain `remove` keeps
config and data while `purge` keeps the data and drops the conffile, and print
the measured glibc floor per binary (server/CLI 2.34, agent 2.39).
