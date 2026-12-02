# Test topologies

`tools/topology.json` defines the nodes of the CLAUDE.md test topology once. `local.ts` builds it
as Docker containers on this machine and `lima.ts` as Lima VMs; OpenTofu (`tools/tofu/aws`) and
`aws.ts` build it as spot instances on AWS. `deploy.ts` deploys Atellar over SSH on the Lima and
AWS nodes. The end-to-end checks (`scripts/ts/suite.ts`) run against any of them through the
access functions of `local.ts`, `lima.ts` and `aws.ts`.

## Local

`local.ts` runs the whole topology in containers, labeled `atellar-e2e=local` and named
`atl-e2e-*`; `down` removes only those. Local files (host CLI, its config, the image tarball) live
in `.e2e/local/` (gitignored).

```sh
bun tools/ts/local.ts up                  # build images, Postgres, Hub, 3 Managers, NATs, 6 workers
bun test scripts/ts/local.test.ts         # end-to-end checks (setup is idempotent, rerun freely)
bun tools/ts/local.ts status              # clusters and nodes
bun tools/ts/local.ts exec c1-w2 'wg show'
bun tools/ts/local.ts logs c2-w2          # agent log
bun tools/ts/local.ts nat nat-b symmetric # force relaying (back: cone)
bun tools/ts/local.ts down
```

- Networks: `public` 10.91.0.0/24 (every public address, Hub and Managers, internet through
  Docker), `seg-a` 10.91.1.0/24 and `seg-b` 10.91.2.0/24 (internal, no route out). The Hub listens
  on 127.0.0.1:7440 too, for the host CLI.
- Workers are privileged containers from the Dockerfile's `node` stage (containerd, runc, the
  agent). `/var/lib/containerd` is a volume, since overlay snapshots fail on the container's own
  overlay. The system image for the DNS and ingress DaemonSets is imported into each worker's
  containerd, so no registry is needed.
- NATs are Alpine containers with iptables MASQUERADE. Like a home router they drop unsolicited
  UDP to themselves before conntrack confirms it; otherwise a hole punch packet that arrives first
  takes the port the other side's mapping needs.
- Cluster c1's Manager uses Postgres, c2 and c3 the memory store.

## Lima

`lima.ts` runs the topology as nine Alpine VMs named `atl-e2e-*`, one kernel per node, cloned
from the `atellar-template` VM (built on the first `up` by `lima/template.sh`, with every package
any role needs, so a clone downloads nothing). It needs Lima 2 (`brew install lima`), Go, Docker
(the image build) and Bun. Local files live in `.e2e/lima/` (gitignored).

```sh
bun tools/ts/lima.ts up                   # template (once), VMs, networks, routes, role setup (deploy/node.sh)
bun tools/ts/lima.ts build                # operator CLI and arm64 image from the working tree
bun tools/ts/lima.ts ship                 # binary and image onto the system VM and the workers
bun tools/ts/lima.ts control-plane        # Postgres, Pebble, Hub, Managers (empty state)
bun tools/ts/lima.ts join                 # workers into their clusters, waits until ready
bun test scripts/ts/lima.test.ts          # end-to-end checks
ssh -F .e2e/lima/ssh_config c1-w2         # any node by name
ssh -F .e2e/lima/ssh_config nat-b sudo atellar-nat symmetric   # force relaying (back: cone)
bun tools/ts/lima.ts down                 # deletes the VMs; the template and the networks stay
```

- Networks: three Lima `user-v2` networks (no root), added to `~/.lima/_config/networks.yaml` by
  `up`: `atl-public` 192.168.110.0/24, `atl-seg-a` 192.168.111.0/24, `atl-seg-b` 192.168.112.0/24.
  DHCP assigns the addresses; `up` reads them into `.e2e/lima/nodes.json`.
- Every `user-v2` network has its own gateway to the internet, so a segment is isolated by
  routing only: a node's default route is on the public network, and a worker without a public
  address has a single interface in its segment with its default route at that segment's NAT VM.
- The host does not reach VM addresses. Lima forwards the Hub to 127.0.0.1:7450 for the host CLI
  and nothing else.
- VMs have 1 CPU, 512 MiB and a 4 GiB disk; the system VM has 1 GiB.
- `up` is idempotent. After the VMs restart, run it again (routes are not persistent) and
  redeploy from `control-plane`, since the addresses may have changed.

## AWS

OpenTofu creates the AWS resources (eu-north-1, the cheapest region near Turkey; arm64 spot
instances in the zone where it costs least right now): network, instances, SSH key. `aws.ts` then
sets every node up, deploys Atellar from the working tree and joins the workers, all over SSH,
one step per command. It
needs `tofu`, Go, Docker (arm64 image builds), Bun and an authenticated `aws` CLI. State, SSH key
and config, the operator CLI and its config live in `.e2e/aws/` (gitignored).

```sh
tofu -chdir=tools/tofu/aws init
tofu -chdir=tools/tofu/aws apply                 # network and instances (~1 min)
tofu -chdir=tools/tofu/aws apply -var min_kernel_worker=c3-w2   # that worker on Debian 11
bun tools/ts/aws.ts setup                        # packages and interfaces (aws/install.sh), role setup (deploy/node.sh)
bun tools/ts/aws.ts build                        # operator CLI and arm64 image from the working tree
bun tools/ts/aws.ts ship                         # binary and image onto the system VM and the workers
bun tools/ts/aws.ts control-plane                # Postgres, Pebble, Hub, Managers (empty state)
bun tools/ts/aws.ts join                         # workers into their clusters, waits until ready
bun test scripts/ts/aws.test.ts                  # end-to-end checks
ssh -F .e2e/aws/ssh_config c1-w2                 # NATed workers jump through system
ssh -F .e2e/aws/ssh_config nat-b sudo atellar-nat symmetric   # force relaying (back: cone)
tofu -chdir=tools/tofu/aws output hourly_usd
tofu -chdir=tools/tofu/aws destroy               # removes everything, also after a failed apply
bun test tools/ts                                # topology rule checks
```

Each command is one step, so a failed one can be rerun alone; after code changes rerun `build`,
`ship`, `control-plane` and `join` (about a minute together). `ship` uploads only the compressed
image, once, to the system VM; the workers fetch the binary
and the image from there, so the upload speed of this machine hardly matters.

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
- relayed: the same pair after `nat nat-b symmetric`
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
  by `aws/install.sh`: containerd and runc on workers, Docker on the system
  VM, iptables and the `atellar-nat` script on NATs; wireguard-tools, nftables, conntrack and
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
