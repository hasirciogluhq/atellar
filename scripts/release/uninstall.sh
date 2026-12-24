#!/usr/bin/env bash
set -euo pipefail

# Set by package.sh; empty in the repository.
RELEASE_VERSION=""

# Removes every Atellar role from this machine: the atellar-hub,
# atellar-manager and atellar-agent services (systemd or OpenRC), the
# node's containers, the network state the agent created, configuration,
# state, logs and the binary. Every step tolerates what is already gone, so
# it can run again. It does not remove the node or cluster from the Hub; run
# `atellar nodes delete <NODE>` there.

SERVICES=(atellar-agent atellar-manager atellar-hub)
CONTAINERD_NS="atellar"
# Routing tables of the agent's domains: 1000 + zone (uint16).
TABLE_MIN=1000
TABLE_MAX=66535
# Protocol of the agent's backbone routes in the main table (0xa7).
BACKBONE_PROTO=167
DIRS=(/etc/atellar /var/lib/atellar /var/log/atellar /run/atellar /sys/fs/bpf/atellar)
BINARY="/usr/local/bin/atellar"

YES=0

die() { echo "error: $*" >&2; exit 1; }
warn() { echo "warning: $*" >&2; }
have() { command -v "$1" >/dev/null 2>&1; }

while [[ $# -gt 0 ]]; do
  case "$1" in
    --yes|-y) YES=1; shift ;;
    -h|--help)
      echo "usage: sudo ./uninstall.sh [--yes]"
      exit 0
      ;;
    *) die "unknown argument: $1" ;;
  esac
done

[[ "${EUID}" -eq 0 ]] || die "run as root (sudo)"

if [[ "${YES}" -ne 1 ]]; then
  echo "this removes the Atellar services, containers, network state, configuration and logs."
  read -r -p "continue? [y/N] " reply
  [[ "${reply}" =~ ^[Yy]$ ]] || die "aborted"
fi

# Services first, so the agent does not recreate what follows.
if [[ -d /run/systemd/system ]]; then
  for svc in "${SERVICES[@]}"; do
    systemctl disable --now "${svc}" 2>/dev/null || true
    rm -f "/etc/systemd/system/${svc}.service"
  done
  systemctl daemon-reload 2>/dev/null || true
fi
if have rc-service; then
  for svc in "${SERVICES[@]}"; do
    [[ -e "/etc/init.d/${svc}" ]] || continue
    rc-service "${svc}" stop 2>/dev/null || true
    rc-update del "${svc}" default 2>/dev/null || true
    rm -f "/etc/init.d/${svc}"
  done
fi

# Containers, their snapshots and images in the agent's containerd namespace.
if have ctr && ctr namespaces ls -q 2>/dev/null | grep -qx "${CONTAINERD_NS}"; then
  for id in $(ctr -n "${CONTAINERD_NS}" containers ls -q 2>/dev/null); do
    ctr -n "${CONTAINERD_NS}" tasks kill -a -s SIGKILL "${id}" 2>/dev/null || true
    ctr -n "${CONTAINERD_NS}" tasks delete -f "${id}" >/dev/null 2>&1 || true
    ctr -n "${CONTAINERD_NS}" containers delete "${id}" 2>/dev/null || true
  done
  for image in $(ctr -n "${CONTAINERD_NS}" images ls -q 2>/dev/null); do
    ctr -n "${CONTAINERD_NS}" images rm "${image}" >/dev/null 2>&1 || true
  done
  ctr namespaces remove "${CONTAINERD_NS}" 2>/dev/null || true
fi

# Container network namespaces, bound at /run/netns/<namespace>_<name>.
for ns in /run/netns/*_*; do
  [[ -e "${ns}" ]] || continue
  umount -l "${ns}" 2>/dev/null || true
  rm -f "${ns}"
done

if have ip; then
  # VRFs atl-vrf<N>, their atl-tx<N>, atl-wg, atl-bb and host veths atl<hex>.
  for dev in /sys/class/net/atl*; do
    [[ -e "${dev}" ]] || continue
    ip link delete "${dev##*/}" 2>/dev/null || true
  done
  ip -4 route flush proto "${BACKBONE_PROTO}" 2>/dev/null || true
  for family in -4 -6; do
    # Zone fwmark rules.
    while ip "${family}" rule del pref 1001 2>/dev/null; do :; done
    # The agent moved the local table rule from 0 to 1002. Remove the moved
    # one only once rule 0 is back, so local addresses never stop working.
    if ip "${family}" rule show | grep -Eq '^0:[[:space:]]+from all lookup local' ||
      ip "${family}" rule add pref 0 lookup local 2>/dev/null; then
      while ip "${family}" rule del pref 1002 lookup local 2>/dev/null; do :; done
    fi
    for table in $(ip "${family}" route show table all 2>/dev/null | sed -n 's/.*[[:space:]]table \([0-9][0-9]*\).*/\1/p' | sort -u); do
      if (( table >= TABLE_MIN && table <= TABLE_MAX )); then
        ip "${family}" route flush table "${table}" 2>/dev/null || true
      fi
    done
  done
else
  warn "ip (iproute2) not found: on a node, atl-* links, routing rules and tables are left in place (reboot clears them)"
fi

# On kernels without TCX the decapsulation program is a clsact filter on the
# ingress of trusted underlay interfaces, named after the program (atellar up
# to version 1).
if have tc; then
  for dev in /sys/class/net/*; do
    dev="${dev##*/}"
    if tc filter show dev "${dev}" ingress 2>/dev/null |
      grep -Eqw 'atellar|from_underlay|from_wireguard'; then
      tc filter del dev "${dev}" ingress pref 1 2>/dev/null || true
    fi
  done
fi

if have nft; then
  nft delete table inet atellar 2>/dev/null || true
else
  warn "nft not found: on a node, the nftables table inet atellar is left in place (reboot clears it)"
fi

# Removing the pins under /sys/fs/bpf/atellar also detaches the TCX and
# cgroup programs, since the stopped agent holds no other reference.
rm -rf "${DIRS[@]}"
rm -f "${BINARY}"

if [[ -n "${RELEASE_VERSION}" ]]; then
  echo "Atellar v${RELEASE_VERSION#v} uninstalled."
else
  echo "uninstall complete."
fi
