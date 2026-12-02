#!/bin/sh
# Prepares one e2e node for its role; tools/ts/deploy.ts runs it as root over SSH:
#   node.sh <role> <inside-cidr>
# The packages are already there (aws/install.sh, the Lima template). inside-cidr is the range
# whose nodes a NAT serves.
set -eux
role=$1 inside=$2

case $role in
system)
  rc-update add docker default
  rc-service docker start
  until docker info >/dev/null 2>&1; do sleep 1; done
  ;;
worker)
  # On Debian (aws/install.sh) containerd already runs under systemd.
  if command -v rc-service >/dev/null; then
    rc-update add containerd default
    rc-service containerd start
  fi
  [ -f /sys/fs/cgroup/cgroup.controllers ] # the agent needs cgroup v2
  modprobe -a wireguard vrf
  mountpoint -q /sys/fs/bpf || mount -t bpf bpf /sys/fs/bpf
  ;;
nat)
  sysctl -qw net.ipv4.ip_forward=1
  cat > /usr/local/bin/atellar-nat <<NAT
#!/bin/sh
# atellar-nat cone|symmetric. cone: MASQUERADE keeps the source port, so hole punching works.
# symmetric: --random-fully picks a new port per destination, so the pair has to be relayed.
# Like a home router, unsolicited UDP to the NAT itself is dropped before conntrack confirms it:
# a confirmed entry would steal the port a hole punch is about to map (SSH stays open).
# The NAT's own packets are not translated: a random port would break the SSH session to it.
set -eu
iptables -D INPUT ! -s $inside -p udp -m conntrack --ctstate NEW -j DROP 2>/dev/null || true
iptables -A INPUT ! -s $inside -p udp -m conntrack --ctstate NEW -j DROP
iptables -t nat -F POSTROUTING
iptables -t nat -A POSTROUTING -s $inside ! -d $inside -m addrtype ! --src-type LOCAL -j MASQUERADE\$([ "\$1" = symmetric ] && echo " --random-fully")
conntrack -F 2>/dev/null || true
echo "nat: \$1"
NAT
  chmod 755 /usr/local/bin/atellar-nat
  /usr/local/bin/atellar-nat cone
  ;;
esac
