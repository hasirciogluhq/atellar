# Local e2e topology on Lima VMs

`atellar-e2e lima` builds the topology of `tools/topology.json` on this machine with one real
kernel per node, at the lowest RAM cost. The Docker topology (`local`) shares one kernel between
all nodes, and AWS costs money and time. The commands are in
[crates/e2e/README.md](../crates/e2e/README.md#lima); this page records why it is built this way.

## 1. Decisions

- **OS: Alpine Linux, `virt` kernel**, for virtualized (arm64, `vz`) and emulated (x86_64, QEMU)
  VMs. No systemd, about 60 MB of RAM in use when idle.
- **One template VM, every other VM is a clone.** A clone downloads nothing.

## 2. Template

`atellar-e2e lima up` builds the template when it is missing, with
`crates/e2e/scripts/lima-template.sh`. By hand:

```sh
brew install lima
limactl create --tty=false --name=atellar-template --cpus 1 --memory 0.5 --disk 4 --mount-none \
  --set '.containerd.system=false | .containerd.user=false' template:alpine
limactl start --tty=false atellar-template
limactl shell atellar-template sudo sh -s < crates/e2e/scripts/lima-template.sh
limactl stop atellar-template
```

Set the size at `create`: Lima cannot shrink a disk later (the default is 4 CPUs, 4 GiB, 100 GiB).

cgroup v2 is mounted; the `wireguard` and `vrf` modules load.

| package group | for |
|---|---|
| containerd, containerd-ctr, runc, iproute2 | workers (the agent) |
| docker | system VM (Hub, Managers, Postgres, Pebble) |
| iptables, conntrack-tools | NAT VMs |
| wireguard-tools, nftables, tcpdump, curl | tests and debugging, the agent uses netlink |

## 3. Clones

```sh
limactl clone --tty=false atellar-template c1-w1
limactl start --tty=false c1-w1
limactl shell c1-w1 <command>
limactl stop c1-w1 && limactl delete c1-w1
```

The template must be stopped while it is cloned. Atellar is built outside the VMs and shipped onto
them.

## 4. Measurements

1 CPU, 512 MiB, 4 GiB disk, idle, no agent running:

| | |
|---|---|
| RAM in use inside the VM | 57 to 63 MB |
| host memory per VM | about 350 MB (VM process) + 66 MB (Lima host agent) |
| disk with all packages | 1.1 GB (bare image: 146 MB) |
| first boot of the template | 52 s |
| restart | 22 s |
| clone | under 1 s (APFS shares the disk file) |
| first boot of a clone | 22 s |

Nine VMs are about 3.7 GB of host memory when idle. Most of the boot time is cloud-init and
Lima's boot scripts, which run on every boot; `plain` mode would skip them.

## 5. Networking

Three Lima `user-v2` networks (no root), as on AWS and in Docker:

| network | members | property |
|---|---|---|
| atl-public 192.168.110.0/24 | system, both NATs, public workers | every node's default route |
| atl-seg-a 192.168.111.0/24 | nat-a, the seg-a workers | no node routes out through it |
| atl-seg-b 192.168.112.0/24 | nat-b, the seg-b workers | no node routes out through it |

A NATed worker has only its segment interface and a default route to its NAT VM, which
masquerades to the public network (`crates/e2e/scripts/node.sh`, shared with AWS).

- `user-v2` carries WireGuard UDP between VMs at a 1500 byte MTU, so `socket_vmnet` (which needs
  `sudo`) is not needed.
- A VM on a `user-v2` network has no separate management interface: its first network is `eth0`
  and SSH from the host arrives over it. The same address in every VM (192.168.5.15) does not
  appear, and SSH survives replacing the default route.
- Every `user-v2` network has its own gateway to the internet and DHCP installs a default route
  on each interface. The public interface has the lower metric, and a NATed worker's route to its
  NAT has none, so the segment gateways are never used. Segments are isolated by routing, not by
  the network itself.
- The first VM on a network starts that network's daemon; a VM that starts at the same moment
  fails. The NATs start first, one by one.
- The host cannot reach VM addresses and nothing is forwarded to it: the CLI runs in the Hub's
  container.
- Segment discovery finds exactly seg-a and seg-b; the pair behind two NATs hole punches and
  falls back to a relay under a symmetric NAT.
- A worker with the agent and the test containers uses about 160 MB of its 512 MiB; the system
  VM (Hub, 3 Managers, Postgres, Pebble in Docker) about 320 MB of 1 GiB.

## 6. Limits

1. DHCP assigns the addresses and the routes are not persistent: after the VMs restart, run `up`
   again and redeploy from `control-plane`.
2. A segment's own gateway still reaches the internet, so a misrouted packet would not be caught
   the way a security group catches it on AWS.
