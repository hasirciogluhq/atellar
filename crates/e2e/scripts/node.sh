#!/bin/sh
# Prepares one e2e machine for its role; src/ssh.rs runs it as root over SSH: node.sh <role>
# The packages are already there (aws-install.sh, lima-template.sh).
set -eux

case $1 in
system)
  rc-update add docker default
  rc-service docker start
  until docker info >/dev/null 2>&1; do sleep 1; done
  ;;
worker)
  # On Debian (aws-install.sh) containerd already runs under systemd.
  if command -v rc-service >/dev/null; then
    rc-update add containerd default
    rc-service containerd start
  fi
  [ -f /sys/fs/cgroup/cgroup.controllers ] # the agent needs cgroup v2
  modprobe -a wireguard vrf
  mountpoint -q /sys/fs/bpf || mount -t bpf bpf /sys/fs/bpf
  ;;
nat) sysctl -qw net.ipv4.ip_forward=1 ;;
esac
