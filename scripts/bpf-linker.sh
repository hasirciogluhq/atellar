#!/bin/sh
# Installs the published bpf-linker, which links the eBPF programs (crates/datapath-ebpf), into
# /usr/local/bin. Building it from source needs the LLVM libraries of the nightly toolchain.
# Run as root; needs curl and zstd.
set -eu
arch=$(uname -m)
case $arch in
  x86_64) sum=0e9b2b30f68898177f1cb6f0ecbfa909a82479473a49a0ef66529fd088e3e410 ;;
  aarch64) sum=248e25f5c6a7242b054bd8f705470abb7a5a79b2b7c07df347c5d7049b783452 ;;
  *) echo "no bpf-linker for $arch" >&2; exit 1 ;;
esac
archive=$(mktemp)
trap 'rm -f "$archive"' EXIT
curl -fsSLo "$archive" "https://github.com/aya-rs/bpf-linker/releases/download/v0.13.0/bpf-linker-$arch-unknown-linux-musl.tar.zst"
echo "$sum  $archive" | sha256sum -c --quiet
tar --zstd -xf "$archive" -C /usr/local/bin bpf-linker
