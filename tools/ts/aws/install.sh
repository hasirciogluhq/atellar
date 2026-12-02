#!/bin/sh
# Installs the packages and brings up the interfaces of one AWS e2e node; tools/ts/aws.ts runs it
# as root over SSH, before deploy/node.sh: install.sh <role> <name> <nics>
set -eux
role=$1 name=$2 nics=$3
hostname "$name"
echo "$name" > /etc/hostname

if command -v apk >/dev/null; then
  apk update
  # The test commands run as `sudo ...` from the login user.
  apk add iproute2 curl doas-sudo-shim
  case $role in
  nat) apk add iptables conntrack-tools ;;
  system)
    apk add docker
    # SSH to NATed workers jumps through this VM; Alpine's sshd forbids forwarding by default.
    sed -i 's/^AllowTcpForwarding no/AllowTcpForwarding yes/' /etc/ssh/sshd_config
    rc-service sshd reload
    ;;
  # wireguard-tools, nftables, iptables, conntrack and tcpdump are for debugging: the agent uses netlink.
  worker) apk add containerd containerd-ctr runc iptables nftables wireguard-tools conntrack-tools tcpdump ;;
  esac
else
  apt-get update
  apt-get install -y wireguard-tools nftables iptables conntrack iproute2 tcpdump curl
  # Debian 11's containerd is too old: static upstream releases.
  v=$(curl -fsSLI -o /dev/null -w '%{url_effective}' https://github.com/containerd/containerd/releases/latest); v=${v##*/v}
  curl -fsSL https://github.com/containerd/containerd/releases/download/v$v/containerd-$v-linux-arm64.tar.gz | tar xz -C /usr/local
  curl -fsSLo /usr/local/sbin/runc https://github.com/opencontainers/runc/releases/latest/download/runc.arm64
  chmod 755 /usr/local/sbin/runc
  curl -fsSLo /etc/systemd/system/containerd.service https://raw.githubusercontent.com/containerd/containerd/v$v/containerd.service
  systemctl daemon-reload
  systemctl enable --now containerd
fi

# Interfaces beyond the first get their address without a default route, so segment traffic stays
# on the segment.
t=$(curl -fsS -X PUT http://169.254.169.254/latest/api/token -H 'X-aws-ec2-metadata-token-ttl-seconds: 300')
md() { curl -fsS -H "X-aws-ec2-metadata-token: $t" http://169.254.169.254/latest/meta-data/network/interfaces/macs/${1:-}; }
until [ "$(md | grep -c .)" -ge "$nics" ]; do sleep 2; done
for mac in $(md); do
  mac=${mac%/}
  [ "$(md $mac/device-number)" = 0 ] && continue
  until dev=$(grep -l "$mac" /sys/class/net/*/address); do sleep 1; done
  dev=$(basename $(dirname $dev))
  ip link set $dev up
  ip addr replace $(md $mac/local-ipv4s | head -1)/$(md $mac/subnet-ipv4-cidr-block | cut -d/ -f2) dev $dev
  while ip route del default dev $dev 2>/dev/null; do :; done
done
