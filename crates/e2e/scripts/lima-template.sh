#!/bin/sh
# Installs everything any e2e node needs into the Lima template VM; src/lima.rs runs it as root:
#   lima-template.sh <amd64|arm64>
# containerd and runc are for workers, Docker for the system VM, iptables and conntrack for NATs;
# wireguard-tools, nftables and tcpdump are for debugging (the agent uses netlink); Go, clang,
# llvm, libbpf and the kernel headers build Atellar and run its root-only unit tests in a VM.
set -eux
apk add containerd containerd-ctr runc iproute2 docker iptables conntrack-tools wireguard-tools \
  nftables tcpdump curl clang llvm libbpf-dev linux-headers
# Alpine's Go is older than the go line of go.mod.
go=$(curl -fsSL 'https://go.dev/VERSION?m=text' | head -1).linux-$1.tar.gz
curl -fsSLo /tmp/go.tgz "https://dl.google.com/go/$go"
echo "$(curl -fsSL "https://dl.google.com/go/$go.sha256")  /tmp/go.tgz" | sha256sum -c
tar -C /usr/local -xzf /tmp/go.tgz
rm /tmp/go.tgz
ln -sf /usr/local/go/bin/go /usr/local/go/bin/gofmt /usr/local/bin/
