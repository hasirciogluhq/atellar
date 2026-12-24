#!/usr/bin/env bash
set -euo pipefail

# Builds the release binary of one target on a machine of its operating system and packs it with
# the install scripts:
#
#   scripts/release/package.sh x86_64-unknown-linux-musl
#
# dist/ receives atellar_<version>_<os>_<arch>.tar.gz and this version's install.sh and
# uninstall.sh. Needs cargo-auditable, which records the dependencies in the binary, so that
# scanners find them there; for the other tools see the build stage of the Dockerfile.

target="${1:?usage: $0 <target triple>}"
cd "$(dirname "$0")/../.."

case "${target}" in
  *-linux-musl) os=linux ;;
  *-apple-darwin) os=darwin ;;
  *) echo "error: unsupported target: ${target}" >&2; exit 1 ;;
esac
case "${target}" in
  x86_64-*) arch=amd64 ;;
  aarch64-*) arch=arm64 ;;
  *) echo "error: unsupported target: ${target}" >&2; exit 1 ;;
esac

# The version of the workspace, which the binary reports too.
version="$(cargo pkgid --package atellar-cli)"
version="${version##*[@#]}"

rustup target add "${target}"
cargo auditable build --release --locked --package atellar-cli --target "${target}"

name="atellar_${version}_${os}_${arch}"
package="dist/${name}"
rm -rf "${package}"
mkdir -p "${package}"
cp "${CARGO_TARGET_DIR:-target}/${target}/release/atellar" LICENSE "${package}/"
for script in install.sh uninstall.sh; do
  sed "s/^RELEASE_VERSION=\"\"$/RELEASE_VERSION=\"${version}\"/" "scripts/release/${script}" >"dist/${script}"
  chmod 755 "dist/${script}"
  cp "dist/${script}" "${package}/"
done
# Without macOS metadata files.
COPYFILE_DISABLE=1 tar -czf "${package}.tar.gz" -C dist "${name}"
rm -rf "${package}"
echo "created ${package}.tar.gz"
