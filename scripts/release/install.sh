#!/usr/bin/env bash
set -euo pipefail

# Atellar release installer. Installs or upgrades the atellar binary; it starts and restarts no
# service. Linux and macOS (operator commands only), amd64 and arm64.
#
#   curl -fsSL https://github.com/hasirciogluhq/atellar/releases/latest/download/install.sh | sudo bash
#   curl -fsSL .../install.sh | sudo bash -s -- --version v2.0.0
#   sudo ./install.sh                  # from an extracted release tarball

# Set by package.sh; empty in the repository, where the default is the latest release.
RELEASE_VERSION=""

RELEASES="https://github.com/hasirciogluhq/atellar/releases"
BIN_DIR="/usr/local/bin"
# Empty when the script comes from a pipe; then the current directory means nothing.
SCRIPT="${BASH_SOURCE[0]:-}"

die() { echo "error: $*" >&2; exit 1; }

usage() {
  cat <<'EOF'
Atellar install.sh

Installs the atellar binary, or replaces an installed one, after checking its
checksum. Does not start or restart any service.

Options:
  --version <tag>   install a specific version (e.g. v2.0.0)
  --latest          install the latest GitHub release
  --local           install the binary next to this script (extracted tarball;
                    the default there)
  -h, --help        show this help
EOF
}

latest_version() {
  local url
  url="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "${RELEASES}/latest")"
  [[ "${url}" == */tag/* ]] || die "failed to find the latest release"
  echo "${url##*/tag/}"
}

sha256() {
  if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d ' ' -f 1
}

# Downloads a release's tarball into a directory, checks it and extracts it there.
download() {
  local version="$1" tarball="$2.tar.gz" dir="$3" expected
  echo "downloading: ${RELEASES}/download/v${version}/${tarball}"
  curl -fsSL "${RELEASES}/download/v${version}/${tarball}" -o "${dir}/${tarball}" ||
    die "no ${tarball} in release v${version}"
  curl -fsSL "${RELEASES}/download/v${version}/SHA256SUMS" -o "${dir}/SHA256SUMS" ||
    die "no checksums in release v${version}"
  expected="$(awk -v file="${tarball}" '$2 == file { print $1 }' "${dir}/SHA256SUMS")"
  [[ -n "${expected}" ]] || die "SHA256SUMS of release v${version} does not name ${tarball}"
  [[ "$(sha256 "${dir}/${tarball}")" == "${expected}" ]] || die "checksum mismatch: ${tarball}"
  tar -xzf "${dir}/${tarball}" -C "${dir}"
}

# Everything runs from here, so that an incomplete download of this script does nothing.
main() {
  local version="" latest=0 local=0 os arch source service installed=()

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --version) [[ -n "${2:-}" ]] || die "--version needs a value"; version="${2#v}"; shift 2 ;;
      --latest) latest=1; shift ;;
      --local) local=1; shift ;;
      -h|--help) usage; exit 0 ;;
      *) die "unknown argument: $1" ;;
    esac
  done

  [[ "${EUID}" -eq 0 ]] || die "run as root (sudo)"
  case "$(uname -s)" in
    Linux) os=linux ;;
    Darwin) os=darwin ;;
    *) die "unsupported os: $(uname -s)" ;;
  esac
  case "$(uname -m)" in
    x86_64|amd64) arch=amd64 ;;
    aarch64|arm64) arch=arm64 ;;
    *) die "unsupported arch: $(uname -m)" ;;
  esac
  echo "platform: ${os}/${arch}"

  if [[ -n "${SCRIPT}" && -z "${version}" && "${latest}" -eq 0 && -f "$(dirname "${SCRIPT}")/atellar" ]]; then
    local=1
  fi
  if [[ "${local}" -eq 1 ]]; then
    source="$(dirname "${SCRIPT}")/atellar"
    [[ -n "${SCRIPT}" && -f "${source}" ]] || die "no atellar binary next to this script"
    echo "using the local package: ${source}"
  else
    [[ "${latest}" -eq 1 ]] || version="${version:-${RELEASE_VERSION}}"
    [[ -n "${version}" ]] || version="$(latest_version)"
    version="${version#v}"
    tmp="$(mktemp -d)"
    trap 'rm -rf "${tmp}"' EXIT
    download "${version}" "atellar_${version}_${os}_${arch}" "${tmp}"
    source="${tmp}/atellar_${version}_${os}_${arch}/atellar"
  fi

  # Renamed into place: running services keep the old file, and no one sees half a binary.
  install -d "${BIN_DIR}"
  install -m 0755 "${source}" "${BIN_DIR}/.atellar.new"
  if ! version="$("${BIN_DIR}/.atellar.new" version)"; then
    rm -f "${BIN_DIR}/.atellar.new"
    die "the binary does not run on this machine; nothing was changed"
  fi
  mv -f "${BIN_DIR}/.atellar.new" "${BIN_DIR}/atellar"
  echo
  echo "Atellar ${version} installed to ${BIN_DIR}/atellar (${os}/${arch})."

  for service in atellar-hub atellar-manager atellar-agent; do
    if [[ -e "/etc/systemd/system/${service}.service" || -e "/etc/init.d/${service}" ]]; then
      installed+=("${service}")
    fi
  done
  if [[ ${#installed[@]} -gt 0 ]]; then
    echo "Restart the services of this machine to run it, the Hub's machine first:"
    if [[ -d /run/systemd/system ]]; then
      echo "  systemctl restart ${installed[*]}"
    else
      for service in "${installed[@]}"; do echo "  rc-service ${service} restart"; done
    fi
    return
  fi

  cat <<'EOF'
Every role runs from this binary. Run the install commands as root; they
add a systemd or OpenRC service and start it.

Hub (needs PostgreSQL; the secret key is 32 random bytes, base64, e.g.
"openssl rand -base64 32"):
  atellar hub install --database-url "postgres://user:pass@localhost:5432/atellar" \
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
}

main "$@"
