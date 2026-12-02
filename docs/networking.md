# Networking

Atellar builds container networking itself: veth pairs, eBPF programs, one VRF per routing domain,
a WireGuard backbone between nodes, nftables for NAT and policy, its own DNS server and ingress
proxy. There is no Linux bridge, no VXLAN and no third-party overlay. Nodes need no network
configuration: paths between them are discovered. The design and the packet formats are in
[plan.md](../plan.md#networking); this page is the operator's view.

## Namespaces

A namespace is global: the same name is the same namespace in every cluster. Its network type is
fixed at creation.

| Type | Addresses | Reaches |
|------|-----------|---------|
| `default` | from the Hub's global pools, unique everywhere | its own and every other Default namespace (limit it with NetworkPolicy), the internet |
| `private` | from its own `--cidr` (one IPv4 and one IPv6 prefix), may overlap with any other namespace | only itself and the internet |

Every container gets one IPv4 and one IPv6 address. The internet is reachable unless the
namespace was created with `--egress=false`. Ingress traffic reaches both types.

```bash
atellar namespaces create shop
atellar namespaces create cust-a --type private \
  --cidr 10.200.0.0/16,fd00:200::/48 --service-cidr 10.201.0.0/16,fd00:201::/108
```

Address pools are Hub flags (defaults shown):

| Flag | Default | Used for |
|------|---------|----------|
| `--default-pool-v4`, `--default-pool-v6` | `10.128.0.0/9`, `fd00:a7e1:1::/48` | containers of Default namespaces |
| `--service-pool-v4`, `--service-pool-v6` | `10.96.0.0/12`, `fd00:a7e1:2::/108` | Service IPs of Default namespaces |
| `--backbone-pool` | `100.64.0.0/10` | one backbone IP per node |

The Hub hands each cluster address blocks; the Manager allocates container addresses from them and
keeps a freed address unused for 10 minutes.

## Backbone and paths

Every node gets a backbone IP on the `atl-bb` device and a WireGuard device `atl-wg` (UDP 51820).
Node-to-node traffic always uses backbone IPs as outer addresses, and WireGuard peers allow only
backbone IPs, so overlapping container addresses never confuse it.

Discovery is automatic. The agent reports its interface addresses; the Manager checks whether the
address a node connects from answers a UDP probe (port 7474) to tell public nodes from nodes behind
NAT; agents probe each other's private addresses to find **segments** (sets of nodes that reach
each other directly over a private network). Per node pair the Manager picks the first path that
works:

| Path | When |
|------|------|
| `underlay` | same segment, the segment is marked trusted, same cluster; no encryption |
| `wireguard-underlay` | same segment; WireGuard over the private addresses |
| `wireguard-direct` | at least one side has a public IP, or both are behind NAT and hole punching works |
| `wireguard-relay` | otherwise, through a relay node |

- Hole punching uses the NAT mappings that directly connected peers observe. A punch that is not up
  within 30 seconds relays for 10 minutes and is then tried again. Symmetric NATs need a relay.
- A relay is a node with a public IP and the label `atellar.io/relay=true`. It
  forwards WireGuard packets unchanged on a per-pair UDP port (51900-51999), so it never sees
  plain text. No node relays unless labeled.
- Segments are untrusted by default. Trust one only if you trust everything on that network:
  `atellar segments trust <segment> true`.
- Inspect and override: `atellar segments list`, `atellar paths list`,
  `atellar paths override <path> --pin wireguard-relay --relay <node>` (also `--forbid-relay`,
  `--disable`, `--clear`).

Pairs in different clusters follow the same rules, coordinated through the Hub; trusted underlay
is only used within one cluster, and a pair's relay belongs to the cluster that plans the pair. A node behind NAT needs at least one public node to
learn its NAT mapping, and a relay node in its cluster for peers it cannot hole punch.

## Datapath

- Each container has a veth pair: `eth0` inside (MTU 1329), `atl<suffix>` on the host. The gateway
  is `169.254.1.1` / `fe80::1`; neighbor entries are static.
- A routing domain is a VRF (`atl-vrf<N>`) with its own routing table: one shared by every Default
  namespace on the node, one per Private namespace. The kernel routes inside it; eBPF only
  encapsulates traffic for other nodes (UDP 7472 over the backbone) and decapsulates what
  arrives, and drops spoofed source addresses.
- Conntrack zones keep overlapping addresses apart; internet egress is masqueraded on the node.
- Programs and maps are pinned under `/sys/fs/bpf/atellar`, so an agent restart or upgrade keeps
  running containers connected. Programs attach with TCX on kernel 6.6 and newer, `clsact` before.

## Services

A Service gives the ready containers matching a selector in one namespace one name, across all
clusters.

```bash
atellar services create web -n shop --selector app=web --port 80:8000
```

- `--mode vip` (default) also allocates a Service IP pair. Connections are balanced by eBPF socket
  hooks when the application connects (no per-packet NAT); traffic that bypasses them (for example
  gVisor) falls back to nftables DNAT. Backends in the same cluster are preferred.
- `--mode dns`: no Service IP; the name resolves to the ready backends' addresses.
- `--port` is `[NAME:]PORT[:TARGET][/udp]`; readiness probes decide which containers are backends.

## DNS

The `dns` system DaemonSet answers on `169.254.1.53` and `fd00:a7e1::53` on every node.
Containers get it in `/etc/resolv.conf` with the cluster domain (`atellar.internal` by default,
agent flag `--dns-domain`) as search path.

- `<name>` resolves in the asking container's namespace, `<name>.<namespace>` in another Default
  namespace (from a Private namespace only its own). A name is a container (including Deployment
  replicas) or a Service.
- Other names go to the node's upstream resolvers.
- Records are pushed by the Manager; DNS keeps answering from the last records while the Manager is
  down.

## Ingress

The `ingress` system DaemonSet runs on nodes labeled `atellar.io/ingress=true` (set it with
`agent join --label` or `atellar nodes label`). Any node that clients can reach can be an ingress
node; labeling a running node takes effect within seconds, without a restart. Containers have no
public ports; everything public goes through ingress.

```bash
atellar ingresses create web -n shop --host shop.example.com --service web --service-port 80
atellar ingresses create db -n shop --protocol tcp --port 5432 --service db --service-port 5432 --proxy-protocol
```

- HTTP Ingresses serve HTTPS by host and path prefix and redirect HTTP to HTTPS. Point the host's
  DNS at your ingress nodes; certificates come from ACME (Let's Encrypt by default; HTTP-01 and
  TLS-ALPN-01), one order per host across all ingress nodes, stored as Secrets in `atellar-system`.
  `atellar ingresses get` shows when the certificate is ready.
- TCP Ingresses open a public port on every ingress node, optionally with a PROXY protocol v2
  header. UDP is not supported.
- To route public traffic with your own proxy, run it as a container and put a TCP Ingress in
  front of its Service: ingress only carries the bytes, and the proxy reaches every Service and
  container of its namespace by name.
- Ingresses are global: any ingress node in any cluster serves every Ingress. It reaches backends
  through an origin tunnel (HTTP/2 over mutual TLS) to the backend node's agent on
  `<backbone ip>:7473`, which connects to the container through its VRF.
- ACME settings are Hub flags (`--acme-directory`, `--acme-email`, `--acme-ca`) and reach the
  ingress DaemonSet automatically.

## NetworkPolicy

Only in Default namespaces; Private namespaces are isolated already. Without policies everything
between Default namespaces is allowed. A policy selects containers by label and restricts their
ingress, egress or both:

```bash
atellar network-policies create db-only-web -n shop --selector app=db \
  --allow-from label:app=web,port:tcp/5432
```

Each `--allow-from` / `--allow-to` is one rule of comma-separated items: `label:k=v` (peer
containers, in the policy's namespace unless `namespace:k=v` selects namespaces by label),
`cidr:PREFIX`, `port:tcp/N`, `port:udp/N`. `--deny-ingress` / `--deny-egress` restrict a direction
without rules.
The Manager compiles policies into address sets; agents enforce them statefully with nftables at
the source node.

## Flows

Agents record flows and drops (with a reason) in eBPF and send them through the Manager to the Hub:
`atellar flows [-n NAMESPACE] [--container NAME] [--node NODE] [--watch]`.

## Ports

| Port | Where | Reached by |
|------|-------|------------|
| TCP 7440 | Hub | CLI, integrations, Managers |
| TCP 7441 | Manager | its nodes (agents, DNS, ingress) |
| UDP 51820 | every node | other nodes (WireGuard) |
| UDP 7474 | every node | the Manager and other nodes (probes) |
| UDP 51900-51999 | relay nodes | nodes whose pair is relayed |
| TCP 80, 443 and every TCP Ingress port | ingress nodes | clients |

UDP 7472 (encapsulation) and TCP 7473 (origin tunnels) only run over the backbone.
