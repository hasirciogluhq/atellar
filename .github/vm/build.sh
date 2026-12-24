#!/bin/bash
# Builds the test VM into the directory $VM: its kernel and its disk.
set -euo pipefail
context=$(dirname "$0")
mkdir -p "$VM"
docker pull -q busybox:1.37
docker save busybox:1.37 -o "$context/busybox.tar"
docker build --output "$VM/root" "$context"
mv "$VM/root/boot/vmlinuz" "$VM/vmlinuz"
truncate -s 4G "$VM/disk"
mkfs.ext4 -q -d "$VM/root" "$VM/disk"
rm -rf "$VM/root" "$context/busybox.tar"
