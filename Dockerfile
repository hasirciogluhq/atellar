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
COPY scripts/bpf-linker.sh /tmp/
RUN /tmp/bpf-linker.sh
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

# A test node of the local e2e topology: containerd, runc, gVisor and the agent in one privileged
# container. The topology's NATs and its stand-in for the internet run it too. curl and conntrack
# are for the tests; iproute2, nftables and wireguard-tools for debugging only: the agent uses
# netlink.
FROM ubuntu:24.04 AS node
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    busybox-static ca-certificates conntrack containerd curl dnsmasq-base iproute2 iptables nftables \
    runc wireguard-tools zstd && rm -rf /var/lib/apt/lists/*
RUN case $(uname -m) in \
    x86_64) sum=d210c3ad2b3f05310d884e153e9a6fedd96b4a243e7756d8f5ae40137f380633a7b0c5189e62ec09fe0f9ac7f4453abd043e727abb185903e2837459851f3c59 ;; \
    aarch64) sum=6e93280ae22421526288dee45e6b034d5c31a807759392f781e6de932c14cd857563506e1b3d70fe1777bce9720763048f14459619e4f6fe8c96522fe907c5cb ;; \
    esac && \
    curl -fsSo /tmp/gvisor "https://storage.googleapis.com/gvisor/releases/release/20261225.0/$(uname -m)/gvisor.tar.zstd" && \
    echo "$sum  /tmp/gvisor" | sha512sum -c - && \
    tar -xf /tmp/gvisor --zstd -C /usr/local/bin && rm /tmp/gvisor
COPY scripts/node-entrypoint.sh /usr/local/bin/node-entrypoint
COPY --from=binary --chmod=755 /atellar /usr/local/bin/atellar
ENTRYPOINT ["/usr/local/bin/node-entrypoint"]

# Alpine brings the CA certificates.
FROM ${BASE} AS release
COPY --from=binary --chmod=755 /atellar /usr/local/bin/atellar
ENTRYPOINT ["/usr/local/bin/atellar"]
