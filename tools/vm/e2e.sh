#!/bin/bash
# The local e2e topology (crates/e2e) inside the development VM on port 2351, without internet:
#   e2e.sh images           saves the images that never change to the VM's share
#   e2e.sh vm               boots the VM and loads them into its Docker
#   e2e.sh build <flags>    `local build <flags>` on this host, then loads the images in the VM
#   e2e.sh run <args>       `atellar-e2e local <args>` in the VM, e.g. `up --no-build`, `test`
# $E2E is the atellar-e2e binary, $FACTOR its timeout factor. Run it from the repository root.
set -euo pipefail
vm=$(dirname "$0")/vm.sh
share=${VM:-/tmp/vm}/share/e2e
E2E=${E2E:-target/release/atellar-e2e}
inside() { T=${T:-3000} "$vm" run 2351 "$1"; }
mkdir -p "$share"
case $1 in
images)
  docker save --platform linux/amd64 -o "$share/base.tar" \
    busybox:1.37 registry:3 postgres:17-alpine ghcr.io/letsencrypt/pebble:2.10.3
  ;;
vm)
  "$vm" up 2351 6000
  inside 'sysctl -qw net.bridge.bridge-nf-call-iptables=0 net.bridge.bridge-nf-call-ip6tables=0
    mkdir -p /root/e2e
    setsid dockerd >/var/log/dockerd.log 2>&1 </dev/null &
    until docker info >/dev/null 2>&1; do sleep 1; done
    docker load -q -i /host/e2e/base.tar'
  ;;
build)
  shift
  "$E2E" local build "$@"
  docker save -o "$share/atellar.tar" atellar-hub:e2e atellar-manager:e2e atellar-agent:e2e atellar:e2e
  inside 'docker load -q -i /host/e2e/atellar.tar'
  ;;
run)
  shift
  cp "$E2E" "$share/atellar-e2e"
  inside "cd /root/e2e && cp /host/e2e/atellar-e2e . && ./atellar-e2e --timeout-factor ${FACTOR:-8} local $*"
  ;;
esac
