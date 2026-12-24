# syntax=docker/dockerfile:1
#
# The atellar image: one binary for every role; nodes pull it to run the DNS and ingress system
# DaemonSets. Build from the repository root:
#   docker build -t atellar .                                      from source
#   docker build --build-context binary=<dir> -t atellar .         from the prebuilt <dir>/atellar
#   docker build --target binary -o <dir> .                        only the binary, into <dir>
# crates/e2e builds every image of the test topologies the second way, unless it is told to build
# from source.

# The base of the release image. A prebuilt binary that is linked to glibc needs ubuntu:24.04.
ARG BASE=alpine:3.22

# The static binary, built on the target platform itself (use a builder of that architecture).
FROM ubuntu:24.04 AS build
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ca-certificates curl gcc libc6-dev libprotobuf-dev make musl-tools protobuf-compiler rustup zstd
WORKDIR /src
# The toolchains and the eBPF linker change rarely, so they come before the sources. The first use
# of a toolchain installs what its rust-toolchain.toml names.
COPY rust-toolchain.toml ./
RUN rustc --version && rustup target add "$(uname -m)-unknown-linux-musl"
COPY crates/datapath-ebpf/rust-toolchain.toml crates/datapath-ebpf/
RUN cd crates/datapath-ebpf && rustc --version
# From source it needs the LLVM libraries of the nightly.
RUN arch=$(uname -m) && case $arch in \
      x86_64) sum=0e9b2b30f68898177f1cb6f0ecbfa909a82479473a49a0ef66529fd088e3e410 ;; \
      aarch64) sum=248e25f5c6a7242b054bd8f705470abb7a5a79b2b7c07df347c5d7049b783452 ;; \
    esac && \
    curl -fsSLo /tmp/linker https://github.com/aya-rs/bpf-linker/releases/download/v0.13.0/bpf-linker-$arch-unknown-linux-musl.tar.zst && \
    echo "$sum  /tmp/linker" | sha256sum -c && \
    tar --zstd -xf /tmp/linker -C /usr/local/bin bpf-linker && rm /tmp/linker
COPY Cargo.toml Cargo.lock LICENSE ./
COPY api/ api/
COPY crates/ crates/
RUN --mount=type=cache,target=/root/.cargo/registry --mount=type=cache,target=/src/target \
    target="$(uname -m)-unknown-linux-musl" && \
    cargo build --release --locked --package atellar-cli --target "$target" && \
    install -D "target/$target/release/atellar" /out/atellar

# Replaced by the directory of a prebuilt binary with --build-context binary=<dir>.
FROM scratch AS binary
COPY --from=build /out/atellar /atellar

# A test node of the local e2e topology: containerd, runc and the agent in one privileged
# container. The topology's NATs and its stand-in for the internet run it too. curl and conntrack
# are for the tests; iproute2, nftables and wireguard-tools for debugging only: the agent uses
# netlink.
FROM ubuntu:24.04 AS node
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    busybox-static ca-certificates conntrack containerd curl dnsmasq-base iproute2 iptables nftables \
    runc wireguard-tools && rm -rf /var/lib/apt/lists/*
COPY scripts/node-entrypoint.sh /usr/local/bin/node-entrypoint
COPY --from=binary --chmod=755 /atellar /usr/local/bin/atellar
ENTRYPOINT ["/usr/local/bin/node-entrypoint"]

# Alpine brings the CA certificates.
FROM ${BASE} AS release
COPY --from=binary --chmod=755 /atellar /usr/local/bin/atellar
ENTRYPOINT ["/usr/local/bin/atellar"]
