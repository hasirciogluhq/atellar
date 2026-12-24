#!/bin/sh
# Entry point of the local test node image (Dockerfile, stage node): prepares
# what a real node's init system provides, starts containerd, and runs the
# agent once `atellar agent join` has written its credentials. The agent is
# restarted when it exits, like a service.
set -eu
mountpoint -q /sys/fs/bpf || mount -t bpf bpf /sys/fs/bpf
mkdir -p /run/atellar /var/log/atellar
# Inside a container cgroup namespace: move every process into a leaf so the
# domain controllers can be delegated to containerd's cgroups. A process that a
# concurrent `docker exec` adds in between makes the delegation fail with EBUSY.
[ -f /sys/fs/cgroup/cgroup.controllers ] || { echo "the agent needs cgroup v2" >&2; exit 1; }
mkdir -p /sys/fs/cgroup/init
until
  xargs -rn1 </sys/fs/cgroup/cgroup.procs >/sys/fs/cgroup/init/cgroup.procs || :
  sed -e 's/ / +/g' -e 's/^/+/' </sys/fs/cgroup/cgroup.controllers >/sys/fs/cgroup/cgroup.subtree_control
do sleep 0.1; done
containerd >/var/log/containerd.log 2>&1 &
until [ -f /etc/atellar/agent.json ]; do sleep 1; done
while true; do
  atellar agent run >>/var/log/atellar/atellar-agent.log 2>&1 || true
  sleep 1
done
