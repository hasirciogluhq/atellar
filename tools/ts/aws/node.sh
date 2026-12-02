#!/bin/sh
# Sets up one AWS e2e node; tools/ts/aws.ts runs it as root over SSH: node.sh <role> <name> <nics> <vpc-cidr>
set -eux
role=$1 name=$2 nics=$3 vpc_cidr=$4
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
    rc-update add docker default
    rc-service docker start
    # SSH to NATed workers jumps through this VM; Alpine's sshd forbids forwarding by default.
    sed -i 's/^AllowTcpForwarding no/AllowTcpForwarding yes/' /etc/ssh/sshd_config
    rc-service sshd reload
    ;;
  worker)
    # wireguard-tools, nftables, iptables, conntrack and tcpdump are for debugging: the agent uses netlink.
    apk add containerd containerd-ctr runc iptables nftables wireguard-tools conntrack-tools tcpdump
    rc-update add containerd default
    rc-service containerd start
    ;;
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

if [ "$role" = worker ]; then
  [ -f /sys/fs/cgroup/cgroup.controllers ] # the agent needs cgroup v2
  modprobe -a wireguard vrf
  mountpoint -q /sys/fs/bpf || mount -t bpf bpf /sys/fs/bpf
fi

if [ "$role" = nat ]; then
  sysctl -qw net.ipv4.ip_forward=1
  cat > /usr/local/bin/atellar-nat <<NAT
#!/bin/sh
# atellar-nat cone|symmetric. cone: MASQUERADE keeps the source port, so hole punching works.
# symmetric: --random-fully picks a new port per destination, so the pair has to be relayed.
# Like a home router, unsolicited UDP to the NAT itself is dropped before conntrack confirms it:
# a confirmed entry would steal the port a hole punch is about to map (SSH stays open).
# The NAT's own packets are not translated: a random port would break the SSH session to it.
set -eu
iptables -D INPUT ! -s $vpc_cidr -p udp -m conntrack --ctstate NEW -j DROP 2>/dev/null || true
iptables -A INPUT ! -s $vpc_cidr -p udp -m conntrack --ctstate NEW -j DROP
iptables -t nat -F POSTROUTING
iptables -t nat -A POSTROUTING -s $vpc_cidr ! -d $vpc_cidr -m addrtype ! --src-type LOCAL -j MASQUERADE\$([ "\$1" = symmetric ] && echo " --random-fully")
conntrack -F 2>/dev/null || true
echo "nat: \$1"
NAT
  chmod 755 /usr/local/bin/atellar-nat
  /usr/local/bin/atellar-nat cone
fi
