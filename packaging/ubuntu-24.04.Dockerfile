# The build image for the shipped packages.
#
# The baseline is **Ubuntu 24.04 (glibc 2.39)**: a binary only runs on a glibc
# at least as new as the one it linked against, so building here sets the
# compatibility floor (Ubuntu 24.04+/Mint 22+/Debian 13+/Fedora 40+). Do not
# move the base image without re-measuring that floor.
#
# The native deps are the union of what the three binaries' build scripts need:
#   build-essential, cmake, ninja-build   cc + aws-lc-sys (rustls -> aws-lc-rs)
#   pkg-config, libclang-dev              pipewire-sys / libspa-sys bindgen
#   clang                                 clang-sys driver (LIBCLANG_PATH below)
#   libpipewire-0.3-dev                   pkg-config libpipewire-0.3 + libspa-0.2
#   libxcb1-dev, libwayland-dev           xcap X11 / Wayland paths
#   libgbm-dev, libegl-dev                libwayshot-xcap, khronos-egl
# `lld` is deliberately absent: no link here needs `-fuse-ld=lld` (that is
# LARG's vendored-SDL rpath, not screen-spy's).
#
# There is no rust-toolchain.toml in this workspace; CI pins `stable` via
# dtolnay/rust-toolchain, so the image installs `stable`.
FROM ubuntu:24.04

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
      build-essential cmake ninja-build pkg-config clang libclang-dev \
      libpipewire-0.3-dev libxcb1-dev libwayland-dev libgbm-dev libegl-dev \
      curl ca-certificates git xz-utils \
    && rm -rf /var/lib/apt/lists/*

# 24.04's clang is 18, and clang-sys does not search /usr/lib/llvm-*/lib on its
# own.
ENV LIBCLANG_PATH=/usr/lib/llvm-18/lib

RUN curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
      | sh -s -- -y --profile minimal --default-toolchain stable

ENV PATH=/root/.cargo/bin:$PATH
