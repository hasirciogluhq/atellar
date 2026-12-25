# Test topologies

`tools/topology.json` defines the nodes of the CLAUDE.md test topology once. `atellar-e2e` builds it
as Docker containers on this machine (`local`), as Lima VMs (`lima`), or sets it up on spot
instances that OpenTofu (`tools/tofu/aws`) creates on AWS (`aws`). The end-to-end checks
(`src/suite.rs`) run against any of them through the same access functions (`Access` in
`src/deploy.rs`). Run it from the repository root:

```sh
alias e2e='cargo run -q -p atellar-e2e --'
```

These commands work on every running topology, here with `local`:

```sh
e2e local test                       # end-to-end checks (setup is idempotent, rerun freely)
e2e local test --only relay          # only the checks whose name contains the text
e2e local load                       # throughput between containers, to compare versions
e2e local status                     # clusters and nodes
e2e local cli containers list -n e2e # the operator CLI, run next to the Hub
e2e local exec c1-w2 wg show
e2e local logs c2-w2                 # agent log
e2e local nat nat-b symmetric        # force relaying (back: cone)
```

`--timeout-factor` (or `ATELLAR_E2E_TIMEOUT_FACTOR`) stretches every timeout, for slow machines.

## Binaries

Each role has its own image with its own binary, so versions can be mixed role by role. `build`
(and `local up`, which includes it) takes paths of Linux binaries for the topology's architecture:
`--binary` for every role, `--hub`, `--manager`, `--agent` and `--system` (the image of the DNS and
ingress DaemonSets) for one. A role without a binary is built from source by the Dockerfile.

```sh
e2e local up --binary target/debug/atellar
e2e local up --binary old/atellar --agent target/debug/atellar
```

The operator CLI of the checks is the Hub's binary. Images with a binary that is linked to glibc are
based on Ubuntu, others on Alpine like the release image. On Lima and AWS the agent's binary must be
static, because it runs on the Alpine nodes themselves.

## Local

`local` runs the whole topology in containers, labeled `atellar-e2e` and named `atl-e2e-*`; `down`
removes only those. Files live in `.e2e/local/` (gitignored). It needs Docker on a machine with
cgroup v2 and the kernel modules `vrf` and `wireguard`, and nothing else. Where the module
`br_netfilter` is loaded, `net.bridge.bridge-nf-call-iptables` must be 0, otherwise Docker's firewall
drops what NATed workers send to their NAT; `up` checks it.

```sh
e2e local build [binaries]           # the images
e2e local up [binaries]              # images, PostgreSQL, Hub, 3 Managers, NATs, 6 workers
e2e local up --no-build              # the same with the images that Docker has
e2e local upgrade [binaries]         # replaces Hub, Managers and agents while everything runs
e2e local down
```

`upgrade` follows the order of docs/operations.md. It fails when a container restarts or requests
between containers pause for longer than 5 seconds. CI runs it from the last version in Go.

In a CI job on Linux:

```sh
sudo modprobe -a vrf wireguard
cargo build -p atellar-cli -p atellar-e2e
target/debug/atellar-e2e local up --binary target/debug/atellar
target/debug/atellar-e2e local test
```

- Networks: `public` 10.91.0.0/24 (every public address, Hub and Managers), `seg-a` 10.91.1.0/24 and
  `seg-b` 10.91.2.0/24 (internal, no route out).
- The topology does not use the real internet. `internet` on the public network is the workers' DNS
  server and `example.com`; `registry` is Docker Hub (`registry-1.docker.io`), with a certificate of
  a CA that the workers trust. `up` pushes the system image and the image of the test servers to it,
  and the agents pull them through their NATs.
- Workers are privileged containers from the Dockerfile's `node` stage (containerd, runc, the
  agent). `/var/lib/containerd` is a volume, since overlay snapshots fail on the container's own
  overlay.
- NATs are containers with iptables MASQUERADE. Like a home router they drop unsolicited UDP to
  themselves before conntrack confirms it; otherwise a hole punch packet that arrives first takes
  the port the other side's mapping needs.
- Cluster c1's Manager uses PostgreSQL, c2 and c3 the memory store.

## Lima

`lima` runs the topology as nine Alpine VMs named `atl-e2e-*`, one kernel per node, cloned from the
`atellar-template` VM (built on the first `up` by `scripts/lima-template.sh`, with every package any
role needs, so a clone downloads nothing). It needs Lima 2 and Docker (the image build). Files live
in `.e2e/lima/` (gitignored).

```sh
e2e lima up                          # template (once), VMs, networks, routes, role setup (scripts/node.sh)
e2e lima build [binaries]            # images, for this machine's architecture
e2e lima ship                        # images onto the system VM, binary and system image onto the workers
e2e lima control-plane               # PostgreSQL, Pebble, Hub, Managers (empty state)
e2e lima join                        # workers into their clusters, waits until ready
e2e lima test
ssh -F .e2e/lima/ssh_config c1-w2    # any node by name
e2e lima down                        # deletes the VMs; the template and the networks stay
```

- Networks: three Lima `user-v2` networks (no root), added to `~/.lima/_config/networks.yaml` by
  `up`: `atl-public` 192.168.110.0/24, `atl-seg-a` 192.168.111.0/24, `atl-seg-b` 192.168.112.0/24.
  DHCP assigns the addresses; `up` reads them into `.e2e/lima/nodes.json`.
- Every `user-v2` network has its own gateway to the internet, so a segment is isolated by
  routing only: a node's default route is on the public network, and a worker without a public
  address has a single interface in its segment with its default route at that segment's NAT VM.
- This machine does not reach VM addresses, and nothing is forwarded to it: the CLI runs in the
  Hub's container.
- VMs have 1 CPU, 512 MiB and a 4 GiB disk; the system VM has 1 GiB.
- `up` is idempotent. After the VMs restart, run it again (routes are not persistent) and
  redeploy from `control-plane`, since the addresses may have changed.

## AWS

OpenTofu creates the AWS resources (eu-north-1, the cheapest region near Turkey; arm64 spot
instances in the zone where it costs least right now): network, instances, SSH key. `aws` then
sets every node up, deploys Atellar and joins the workers, all over SSH, one step per command. It
needs `tofu`, Docker (arm64 images) and an authenticated `aws` CLI. State, SSH key and config live
in `.e2e/aws/` (gitignored).

```sh
tofu -chdir=tools/tofu/aws init
tofu -chdir=tools/tofu/aws apply                                # network and instances (~1 min)
tofu -chdir=tools/tofu/aws apply -var min_kernel_worker=c3-w2   # that worker on Debian 11
e2e aws setup                        # packages and interfaces (scripts/aws-install.sh), role setup (scripts/node.sh)
e2e aws build [binaries]             # arm64 images
e2e aws ship                         # images onto the system VM, binary and system image onto the workers
e2e aws control-plane                # PostgreSQL, Pebble, Hub, Managers (empty state)
e2e aws join                         # workers into their clusters, waits until ready
e2e aws test
ssh -F .e2e/aws/ssh_config c1-w2     # NATed workers jump through system
tofu -chdir=tools/tofu/aws output hourly_usd
tofu -chdir=tools/tofu/aws destroy   # removes everything, also after a failed apply
```

Each command is one step, so a failed one can be rerun alone; after code changes rerun `build`,
`ship`, `control-plane` and `join`. `ship` uploads only the compressed images, once, to the system
VM; the workers fetch the binary and the system image from there, so the upload speed of this
machine hardly matters.

Safety: every resource carries `Project=atellar-e2e` (provider default tags) and lives in its own
VPC; `destroy` removes exactly what the state holds.

### Nodes

| node   | role                    | cluster | segment | public IP | egress       | relay |
|--------|-------------------------|---------|---------|-----------|--------------|-------|
| system | Hub, 3 Managers, Postgres (Docker) | - | - | yes      | direct       | -     |
| nat-a  | NAT for seg-a           | -       | -       | yes       | direct       | -     |
| nat-b  | NAT for seg-b           | -       | -       | yes       | direct       | -     |
| c1-w1  | worker                  | c1      | seg-a   | yes       | direct       | yes   |
| c1-w2  | worker                  | c1      | seg-b   | no        | nat-b        | -     |
| c2-w1  | worker                  | c2      | seg-b   | yes       | direct       | yes   |
| c2-w2  | worker                  | c2      | seg-a   | no        | nat-a        | -     |
| c3-w1  | worker                  | c3      | seg-a   | yes       | direct       | yes   |
| c3-w2  | worker                  | c3      | -       | yes       | direct       | -     |

Paths this exercises:

- underlay (WireGuard over the segment): c1-w1/c3-w1/c2-w2 in seg-a, c1-w2/c2-w1 in seg-b
- direct: every pair with a public side, e.g. c1-w1 and c1-w2, c2-w1 and c2-w2, c3-w1 and c3-w2
- hole punched: c1-w2 and c2-w2 (both NATed, different segments, both NATs cone)
- relayed: the same pair after `e2e aws nat nat-b symmetric`
- cluster c1 spans two segments; seg-a is shared by c1, c2 and c3; c3-w2 has no underlay at all

Public IPs are open to the internet on every port: this is a short lived test network.

### How segments and NAT are modeled

All subnets of one VPC route to each other, so isolation is done with security groups:

- **Public network**: public nodes have their primary interface in the public subnet with an
  auto-assigned public IP. The public security group admits everything from outside 10.0.0.0/8. Traffic between
  two nodes' public IPs goes through the internet gateway and arrives with a public source, so it
  passes; a node's private address in the public subnet is unreachable from inside the VPC.
- **Segments**: one subnet and one security group per segment. The group admits all traffic only
  from its own members, so segments cannot reach each other. A public worker in a segment gets a
  second interface there (address only, no default route); a NATed worker has a single interface
  in its segment.
- **NAT**: each segment's route table sends `0.0.0.0/0` to that segment's NAT instance (t4g.nano,
  iptables MASQUERADE, source/destination check off). The NAT joins the segment's security group so
  its clients can reach it. Each NATed worker has its own NAT, so the two NATed workers never share
  a public IP: no hairpinning, and their pair really needs hole punching or a relay. `cone` keeps
  source ports (hole punching works), `symmetric` (`--random-fully`) picks a new port per
  destination (hole punching fails, the Manager has to relay).
- The system VM is not a NAT: Docker owns its iptables FORWARD chain, and NATed workers reaching
  the Hub on the system VM's own public IP would have to hairpin through it.

### Images

- **Alpine** (latest official `alpine-3.*-aarch64-uefi-tiny` AMI) on every node, set up
  by `scripts/aws-install.sh`: containerd and runc on workers, Docker on the system
  VM, iptables on NATs; wireguard-tools, nftables, conntrack and
  tcpdump are for debugging only. The agent needs cgroup v2, which current Alpine boots with.
- **`min_kernel_worker=<worker>`** runs that worker on Debian 11 (kernel 5.10, the plan's minimum)
  instead, set up with upstream containerd and runc. Debian 11 rather than Amazon
  Linux 2: AL2's systemd 219 runs cgroup v1, so the cgroup v2 socket hooks the plan relies on
  could not be tested there, and AL2 is past end of support. Use a public worker (e.g. `c3-w2`).

### Cost

About **$0.05/h** for the full topology in eu-north-1's cheapest zone (picked at `apply` from
current spot prices; December 2026): system t4g.small ~$0.003, 6 x t4g.micro ~$0.007, 2 x t4g.nano
~$0.001, 7 public IPv4 x $0.005 = $0.035, ~40 GB gp3 ~$0.004. Public IPv4 is the largest item. With a $2
budget that is roughly 30 hours of uptime, so run `destroy` when idle.
