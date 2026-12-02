#!/usr/bin/env bash
set -euo pipefail

# Atellar release installer. Downloads and installs the atellar binary. It
# does not start any service.
#
#   curl -fsSL https://github.com/hasirciogluhq/atellar/releases/latest/download/install.sh | sudo bash
#   curl -fsSL .../install.sh | sudo bash -s -- --version v0.1.0
#   sudo ./install.sh --local          # from extracted tarball

# Set at release build time by package.sh (empty in repo = prompt/latest).
RELEASE_VERSION=""

GITHUB_REPO="hasirciogluhq/atellar"
INSTALL_BIN="/usr/local/bin"

VERSION=""
LOCAL=0
USE_LATEST=0

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
WORK_DIR=""
ARCH=""

die() { echo "error: $*" >&2; exit 1; }
require_root() { [[ "${EUID}" -eq 0 ]] || die "run as root (sudo)"; }

usage() {
  cat <<'EOF'
Atellar install.sh

Installs the atellar binary.
Auto-detects linux/amd64 or linux/arm64 from the universal release tarball.
Does not start any service; see the next steps printed after install.

Options:
  --version <tag>   install specific version (e.g. v0.1.0)
  --latest          install latest GitHub release (default when non-interactive)
  --local           use package next to this script (extracted tarball)
  -h, --help        show this help
EOF
  exit 0
}

detect_arch() {
  local machine
  machine="$(uname -m)"
  case "${machine}" in
    x86_64|amd64) echo "amd64" ;;
    aarch64|arm64) echo "arm64" ;;
    *) die "unsupported arch: ${machine} (linux amd64/arm64 only)" ;;
  esac
}

detect_os() {
  local os
  os="$(uname -s | tr '[:upper:]' '[:lower:]')"
  case "${os}" in
    linux) ;;
    *) die "unsupported os: ${os} (linux only)" ;;
  esac
}

fetch_latest_version() {
  local tag
  tag="$(curl -fsSL "https://api.github.com/repos/${GITHUB_REPO}/releases/latest" \
    | grep -m1 '"tag_name"' \
    | sed -E 's/.*"tag_name":[[:space:]]*"v?([^"]+)".*/\1/')"
  [[ -n "${tag}" ]] || die "failed to fetch latest release"
  echo "${tag}"
}

prompt_version() {
  local input=""
  echo ""
  echo "Atellar install"
  echo "GitHub: https://github.com/${GITHUB_REPO}/releases"
  echo ""
  if [[ -t 0 ]]; then
    read -r -p "Version to install (e.g. v0.1.0, empty = latest): " input
  elif [[ -e /dev/tty ]]; then
    read -r -p "Version to install (e.g. v0.1.0, empty = latest): " input < /dev/tty
  else
    USE_LATEST=1
    return
  fi
  if [[ -z "${input}" ]]; then
    USE_LATEST=1
    return
  fi
  VERSION="${input}"
}

resolve_version() {
  # A release copy installs its own version unless asked for another.
  if [[ -n "${RELEASE_VERSION}" && -z "${VERSION}" && "${USE_LATEST}" -eq 0 ]]; then
    VERSION="${RELEASE_VERSION#v}"
    echo "release: v${VERSION}"
    return
  fi
  if [[ "${USE_LATEST}" -eq 1 ]]; then
    VERSION="$(fetch_latest_version)"
    echo "latest release: v${VERSION}"
    return
  fi
  if [[ -z "${VERSION}" ]]; then
    if [[ -t 0 ]] || [[ -e /dev/tty ]]; then
      prompt_version
      [[ "${USE_LATEST}" -eq 1 ]] && VERSION="$(fetch_latest_version)" && echo "latest release: v${VERSION}"
    else
      VERSION="$(fetch_latest_version)"
      echo "latest release: v${VERSION}"
    fi
  fi
  VERSION="${VERSION#v}"
}

find_extracted_root() {
  local base="$1"
  local ver="$2"
  local candidates=(
    "${base}/atellar_${ver}_linux"
    "${base}/atellar-${ver}"
    "${base}"
  )
  for dir in "${candidates[@]}"; do
    if [[ -f "${dir}/VERSION" ]]; then
      echo "${dir}"
      return 0
    fi
  done
  die "failed to extract release package (atellar_${ver}_linux not found)"
}

resolve_bin_dir() {
  local root="$1"
  local arch="$2"

  if [[ -d "${root}/${arch}/bin" ]]; then
    echo "${root}/${arch}/bin"
    return
  fi
  if [[ -d "${root}/bin" ]]; then
    echo "${root}/bin"
    return
  fi
  die "binary directory not found: ${root}/${arch}/bin"
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version) VERSION="${2:-}"; shift 2 ;;
    --latest) USE_LATEST=1; shift ;;
    --local) LOCAL=1; shift ;;
    -h|--help) usage ;;
    *) die "unknown argument: $1" ;;
  esac
done

require_root
detect_os
ARCH="$(detect_arch)"
echo "platform: linux/${ARCH}"

if [[ "${LOCAL}" -eq 1 ]] || [[ -d "${SCRIPT_DIR}/amd64/bin" ]] || [[ -d "${SCRIPT_DIR}/bin" ]]; then
  WORK_DIR="${SCRIPT_DIR}"
  echo "using local release package: ${WORK_DIR}"
else
  resolve_version
  TARBALL="atellar_${VERSION}_linux.tar.gz"
  URL="https://github.com/${GITHUB_REPO}/releases/download/v${VERSION}/${TARBALL}"
  TMP_DIR="$(mktemp -d)"
  trap 'rm -rf "${TMP_DIR}"' EXIT
  echo "downloading: ${URL}"
  curl -fsSL "${URL}" -o "${TMP_DIR}/${TARBALL}"
  tar -xzf "${TMP_DIR}/${TARBALL}" -C "${TMP_DIR}"
  WORK_DIR="$(find_extracted_root "${TMP_DIR}" "${VERSION}")"
fi

BIN_DIR="$(resolve_bin_dir "${WORK_DIR}" "${ARCH}")"
echo "binary source: ${BIN_DIR}"

[[ -f "${BIN_DIR}/atellar" ]] || die "binary not found: ${BIN_DIR}/atellar"

echo "installing atellar (linux/${ARCH})..."
install -m 0755 "${BIN_DIR}/atellar" "${INSTALL_BIN}/atellar"

INSTALLED_VERSION="${VERSION}"
if [[ -z "${INSTALLED_VERSION}" && -f "${WORK_DIR}/VERSION" ]]; then
  INSTALLED_VERSION="$(tr -d '[:space:]' < "${WORK_DIR}/VERSION" | sed 's/^v//')"
fi
[[ -n "${INSTALLED_VERSION}" ]] || INSTALLED_VERSION="unknown"

cat <<EOF

Atellar v${INSTALLED_VERSION#v} installed to ${INSTALL_BIN}/atellar (linux/${ARCH}).
Every role runs from this binary. Run the install commands as root; they
add a systemd or OpenRC service and start it.

Hub (needs PostgreSQL; the secret key is 32 random bytes, base64, e.g.
"openssl rand -base64 32"):
  atellar hub install --database-url "postgres://user:pass@localhost:5432/atellar" \\
    --admin-token <ADMIN_TOKEN> --secret-key <SECRET_KEY>

Operator machine (the CA hash is in the Hub's log):
  atellar login --hub <HUB>:7440 --token <ADMIN_TOKEN> --ca-cert-hash <CA_HASH>
  atellar clusters create <CLUSTER>
  atellar join-tokens create --kind manager --cluster <CLUSTER>
  atellar join-tokens create --cluster <CLUSTER>

Manager of the cluster (a separate host, not a node):
  atellar manager join --hub <HUB>:7440 --token <MANAGER_TOKEN> --ca-cert-hash <CA_HASH>
  atellar manager install --advertise <MANAGER_IP>:7441

Every node (install and start containerd first):
  atellar agent join --manager <MANAGER_IP>:7441 --token <NODE_TOKEN> --ca-cert-hash <CA_HASH>
  atellar agent install

Remove everything again with uninstall.sh.

EOF
