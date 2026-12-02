#!/bin/sh
# Installs everything any e2e node needs into the Lima template VM; tools/ts/lima.ts runs it as
# root: template.sh <go-archive> <sha256>
# containerd and runc are for workers, Docker for the system VM, iptables and conntrack for NATs;
# wireguard-tools, nftables and tcpdump are for debugging (the agent uses netlink); Go, clang,
# llvm, libbpf and the kernel headers build Atellar and run its root-only unit tests in a VM.
set -eux
apk add containerd containerd-ctr runc iproute2 docker iptables conntrack-tools wireguard-tools \
  nftables tcpdump curl clang llvm libbpf-dev linux-headers
# Alpine's Go is older than the go line of go.mod.
curl -fsSLo /tmp/go.tgz "https://go.dev/dl/$1"
echo "$2  /tmp/go.tgz" | sha256sum -c
tar -C /usr/local -xzf /tmp/go.tgz
rm /tmp/go.tgz
ln -sf /usr/local/go/bin/go /usr/local/go/bin/gofmt /usr/local/bin/
