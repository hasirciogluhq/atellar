# Test topologies

`topology.ts` defines the nodes of the CLAUDE.md test topology once; `local.ts` builds it as Docker
containers on this machine, `aws.ts` as spot instances.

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

## AWS

`aws.ts` builds the CLAUDE.md test topology on AWS (eu-north-1, the cheapest region near Turkey; arm64 spot instances) and tears it
down again. It only needs Bun and an authenticated `aws` CLI. Local files (key, ssh config, state,
cost ledger) live in `.e2e/aws/` (gitignored).

```sh
bun tools/ts/aws.ts up [--min-kernel c3-w2]   # template AMI, network, all nodes, self check
bun tools/ts/aws.ts status                    # node table, instance states, spend
bun tools/ts/aws.ts push dist/atellar         # to system + workers, /usr/local/bin/atellar
bun tools/ts/aws.ts push f --to c1 --dest /etc/atellar/f
bun tools/ts/aws.ts run workers 'sudo rc-service containerd status'
bun tools/ts/aws.ts ssh c1-w2                 # NATed workers jump through system
bun tools/ts/aws.ts nat nat-b symmetric       # force relaying for NATed pairs (back: cone)
bun tools/ts/aws.ts cost
bun tools/ts/aws.ts down                      # also after a failed up
bun test tools/ts                             # topology rule checks
```

Scripts in `scripts/ts` read node addresses from `.e2e/aws/state.json` and can use
`ssh -F .e2e/aws/ssh_config <node>`.

Safety: every resource carries `Project=atellar-e2e`; `down` selects only by that tag and re-reads
the tag of each resource right before deleting it.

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

Ports open on public IPs are in `topology.ts` (`PUBLIC_PORTS`): UDP 51820-51999 (WireGuard and
relay ports), UDP 7474 (probes), TCP 80/443 (ingress), TCP 7440-7449 (Hub and Managers), SSH from the operator only.

### How segments and NAT are modeled

All subnets of one VPC route to each other, so isolation is done with security groups:

- **Public network**: public nodes have their primary interface in the public subnet with an
  Elastic IP. The public security group only admits sources outside 10.0.0.0/8. Traffic between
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

`up` ends with a check: NATed workers egress with their NAT's public IP, and every worker can ping
another worker's private addresses only inside a shared segment.

### Images

- **Alpine** (latest official `alpine-3.*-aarch64-uefi-tiny` AMI) is the template: containerd, runc,
  gVisor `runsc`, Docker (enabled on the system VM only), wireguard-tools, nftables, iptables,
  conntrack, iproute2 and tcpdump (debugging only), cgroup v2 (`rc_cgroup_mode=unified`). The
  template is reset (`tiny-cloud --bootstrap reset`), turned into an AMI and terminated; every node
  is a one-time spot instance from that AMI.
- **`--min-kernel <worker>`** runs that worker on Debian 11 (kernel 5.10, the plan's minimum)
  instead, provisioned at boot with upstream containerd and runc. Debian 11 rather than Amazon
  Linux 2: AL2's systemd 219 runs cgroup v1, so the cgroup v2 socket hooks the plan relies on
  could not be tested there, and AL2 is past end of support. Use a public worker (e.g. `c3-w2`).

### Cost

About **$0.05/h** for the full topology in eu-north-1's cheapest zone (picked at `up` from
current spot prices; December 2026): system t4g.small ~$0.003, 6 x t4g.micro ~$0.007, 2 x t4g.nano
~$0.001, 7 public IPv4 x $0.005 = $0.035, ~40 GB gp3 ~$0.004. Public IPv4 is the largest item. `cost` keeps a ledger across
runs; with a $2 budget that is roughly 30 hours of uptime, so run `down` when idle.
