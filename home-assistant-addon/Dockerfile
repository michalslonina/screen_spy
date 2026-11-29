# Screen Spy Home Assistant add-on.
#
# The server is compiled inside the image rather than fetched from a release
# tarball: the release binaries are linked against Ubuntu 24.04's glibc (2.39),
# while the Home Assistant base image is Debian 12 (glibc 2.36). Building on
# `rust:1-bookworm` matches the runtime floor exactly, so the image never
# depends on which Debian release Home Assistant OS ships next.
#
# `home-assistant-addon/` is the add-on directory, but the build context is the
# repository root (see .github/workflows/addon.yml), because the server needs
# the workspace and the vendored arcly fork.

ARG BUILD_FROM=ghcr.io/home-assistant/amd64-base-debian:bookworm

FROM rust:1-bookworm AS build

# Native deps for the server build: libc, cmake/ninja and clang for aws-lc-sys
# (rustls' crypto backend, pulled in by the `webrtc` feature).
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
       build-essential cmake ninja-build pkg-config clang libclang-dev ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Debian 12 ships clang 14; clang-sys does not search /usr/lib/llvm-*/lib.
ENV LIBCLANG_PATH=/usr/lib/llvm-14/lib
ENV CARGO_NET_RETRY=5
ENV CARGO_TERM_COLOR=never

WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY vendor ./vendor

# WHEP is compiled in and stays off at runtime until `webrtc_enabled` is set,
# the same policy as the shipped packages.
RUN cargo build --release --locked --bin screen-spy-server \
      --features screen-spy-server/webrtc

FROM ${BUILD_FROM}

COPY --from=build /src/target/release/screen-spy-server /usr/bin/screen-spy-server
COPY home-assistant-addon/run.sh /run.sh
RUN chmod 0755 /run.sh \
    && /usr/bin/screen-spy-server --version

CMD [ "/run.sh" ]
