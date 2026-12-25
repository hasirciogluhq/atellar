#!/bin/sh
# Installs everything any e2e node needs into the Lima template VM; src/lima.rs runs it as root.
# containerd and runc are for workers, Docker for the system VM, iptables and conntrack for NATs;
# wireguard-tools, nftables and tcpdump are for debugging (the agent uses netlink).
set -eux
apk add containerd containerd-ctr runc iproute2 docker iptables conntrack-tools wireguard-tools \
  nftables tcpdump curl bash
