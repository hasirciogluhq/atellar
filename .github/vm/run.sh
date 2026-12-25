#!/bin/bash
# Runs a test binary as root in a fresh VM with Linux 5.10, the oldest kernel Atellar supports; a
# runner for `cargo test`. $VM is the directory of build.sh.
set -euo pipefail
binary=$1
shift
# The root disk is IDE, because Ubuntu's virtio disk driver is a module, and the only one: the kernel
# names IDE disks in any order. It passes what follows -- to init.
timeout 20m qemu-system-x86_64 -accel kvm -accel tcg -cpu max -smp 4 -m 4096 -nic none -nographic -no-reboot \
  -serial mon:stdio -serial "file:$VM/status" \
  -snapshot -drive "file=$VM/disk,format=raw" -drive "file=$binary,format=raw,if=virtio" \
  -kernel "$VM/vmlinuz" -append "console=ttyS0 root=/dev/sda rw init=/init panic=-1 quiet -- $*" </dev/null
grep -q ^0 "$VM/status"
