#!/bin/bash
# The development VM, see README.md. State lives in $VM (default /tmp/vm); $VM/share is /host inside.
#   vm.sh build                      builds the kernel and the disk (once)
#   vm.sh up <port> [MiB]            boots a VM with a fresh copy of the disk
#   vm.sh run <port> '<command>'     runs a command as root and prints VMEXIT=<status>; T=<seconds>
#   vm.sh down <port>
set -euo pipefail
context=$(cd "$(dirname "$0")" && pwd)
VM=${VM:-/tmp/vm}
mkdir -p "$VM/share"
cd "$VM"
case $1 in
build)
  docker build --network host --output root "$context"
  mv root/boot/vmlinuz vmlinuz
  truncate -s 12G disk
  mkfs.ext4 -q -F -d root disk
  rm -rf root
  ;;
up)
  qemu-img create -q -f qcow2 -b "$PWD/disk" -F raw "run-$2.qcow2"
  setsid qemu-system-x86_64 -accel kvm -accel tcg,thread=multi -cpu max -smp 4 -m "${3:-2000}" -nographic -no-reboot \
    -kernel vmlinuz -append "console=ttyS0 root=/dev/vda rw init=/init net.ifnames=0 mitigations=off quiet" \
    -drive "file=run-$2.qcow2,if=virtio,cache=unsafe" \
    -netdev "user,id=n,hostfwd=tcp:127.0.0.1:$2-:2222" -device virtio-net-pci,netdev=n \
    -virtfs "local,path=$PWD/share,mount_tag=host,security_model=none,multidevs=remap" \
    >"run-$2.log" 2>&1 </dev/null &
  echo $! >"run-$2.pid"
  for _ in $(seq 90); do
    grep "VM READY" "run-$2.log" && exit
    sleep 1
  done
  tail -30 "run-$2.log"
  exit 1
  ;;
run)
  printf '%s\necho VMEXIT=$?\nexit\n' "$3" | timeout "${T:-120}" socat -t 600 - "TCP:127.0.0.1:$2"
  ;;
down)
  kill "$(cat "run-$2.pid")"
  rm -f "run-$2".*
  ;;
esac
